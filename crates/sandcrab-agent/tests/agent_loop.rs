//! The session (front end + engine) and the engine on a real `SandboxExecutor`, against
//! core's fake backend + mock crabd (bash echoes the command, file_read → not_found, other
//! tools → unimplemented), driven by a scripted fake LLM. The engine's own behaviour, with
//! no sandbox at all, is in `engine.rs`.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use std::sync::atomic::Ordering;

use sandcrab_agent::engine::{
    self, CancelSource, CancelToken, EngineConfig, EngineHandle, EventKind, Events,
    SandboxExecutor, ToolExecutor, TurnOutcome,
};
use sandcrab_agent::interrupt::Interrupt;
use sandcrab_agent::llm::fake::{ScriptedLlm, bad_request, reply, text, tool_use};
use sandcrab_agent::llm::{LlmClient, LlmError, Response};
use sandcrab_agent::session::{SessionOptions, run_session};
use sandcrab_agent::tools::anthropic_tools;
use sandcrab_core::testing::{FakeBackend, FakeEvent};
use sandcrab_sdk::{SandboxConfig, Sandcrab, WorkspaceRef};
use serde_json::{Value, json};

fn setup(dir: &Path) -> (Sandcrab, FakeBackend) {
    let t = dir.join("templates/base");
    std::fs::create_dir_all(&t).unwrap();
    std::fs::write(t.join("Dockerfile"), "FROM scratch\n").unwrap();
    std::fs::write(
        t.join("sandcrab.toml"),
        "[template]\nname = \"base\"\nversion = \"0.1.0\"\nimage = \"sandcrab/base:0.1.0\"\n\
         [resources]\nvcpu = 1\nmemory_mb = 512\ndisk_mb = 2048\n",
    )
    .unwrap();
    let backend = FakeBackend::new();
    let sc = Sandcrab::builder()
        .state_dir(dir.join("state"))
        .templates_dir(dir.join("templates"))
        .ready_timeout(Duration::from_secs(5))
        .backend(backend.clone())
        .build()
        .unwrap();
    (sc, backend)
}

/// A command-line session can sit idle for hours: its sandbox lives as long as the session
/// (destroyed when it ends), never removed under it by the 30-minute default TTL (#24).
#[tokio::test]
async fn a_cli_sandbox_has_no_expiry() {
    let dir = tempfile::tempdir().unwrap();
    let (sc, backend) = setup(dir.path());
    let llm = Arc::new(ScriptedLlm::new(vec![reply(vec![text("ok")], "end_turn")]));
    let opts = SessionOptions {
        workspace: Some("idle".into()),
        template: "base".into(),
        max_turns: 5,
        prompt: Some("hi".into()),
        quiet: true,
        ..SessionOptions::default()
    };
    let report = run_session(&sc, llm, opts, &Interrupt::default())
        .await
        .unwrap();
    assert_eq!(report.exit_code, 0);
    let spec = backend.last_spec().expect("a sandbox was spawned");
    assert_eq!(spec.ttl, None, "the CLI sandbox must not expire");
    // It is still destroyed with the session.
    assert!(sc.list_sandboxes().is_empty());
}

fn last_user_blocks(messages: &[Value]) -> Vec<Value> {
    let last = messages.last().unwrap();
    assert_eq!(last["role"], "user");
    last["content"].as_array().unwrap().clone()
}

fn result_json(block: &Value) -> Value {
    serde_json::from_str(block["content"].as_str().unwrap()).unwrap()
}

#[tokio::test]
async fn one_shot_session_runs_tools_and_cleans_up() {
    let dir = tempfile::tempdir().unwrap();
    let (sc, backend) = setup(dir.path());
    let llm = Arc::new(ScriptedLlm::new(vec![
        reply(
            vec![
                text("Creating the page."),
                tool_use(
                    "t1",
                    "file_write",
                    json!({"path": "index.html", "content": "<h1>hi</h1>"}),
                ),
            ],
            "tool_use",
        ),
        // Two calls in one turn: run concurrently, answered in one message, in order.
        reply(
            vec![
                tool_use("t2", "bash", json!({"command": "ls"})),
                tool_use("t3", "bash", json!({"command": "echo hi"})),
            ],
            "tool_use",
        ),
        reply(vec![text("Done.")], "end_turn"),
    ]));
    let opts = SessionOptions {
        workspace: Some("site".into()),
        template: "base".into(),
        max_turns: 10,
        prompt: Some("build a landing page".into()),
        quiet: true,
        ..SessionOptions::default()
    };
    let report = run_session(&sc, llm.clone(), opts, &Interrupt::default())
        .await
        .unwrap();
    assert_eq!(report.exit_code, 0);
    assert_eq!(report.outcome, Some(TurnOutcome::Done));
    assert_eq!(llm.remaining(), 0);

    let reqs = llm.requests();
    assert_eq!(reqs.len(), 3);
    assert_eq!(reqs[0].len(), 1);
    assert_eq!(reqs[0][0]["content"], "build a landing page");

    // mock crabd does not implement file_write → error result with is_error.
    let r1 = last_user_blocks(&reqs[1]);
    assert_eq!(r1.len(), 1);
    assert_eq!(r1[0]["type"], "tool_result");
    assert_eq!(r1[0]["tool_use_id"], "t1");
    assert_eq!(r1[0]["is_error"], true);
    assert_eq!(result_json(&r1[0])["error"]["code"], "unimplemented");

    let r2 = last_user_blocks(&reqs[2]);
    assert_eq!(r2.len(), 2);
    assert_eq!(r2[0]["tool_use_id"], "t2");
    assert_eq!(r2[1]["tool_use_id"], "t3");
    assert!(r2[0].get("is_error").is_none());
    assert_eq!(result_json(&r2[0])["stdout"], "ls");
    assert_eq!(result_json(&r2[1])["stdout"], "echo hi");
    // history is append-only: request N is a prefix of request N+1
    assert_eq!(reqs[1][..reqs[0].len()], reqs[0][..]);
    assert_eq!(reqs[2][..reqs[1].len()], reqs[1][..]);
    assert_eq!(reqs[2][1]["role"], "assistant");
    assert_eq!(reqs[2][1]["content"][0]["text"], "Creating the page.");

    // workspace created, sandbox destroyed
    sc.workspaces().get(WorkspaceRef::parse("site")).unwrap();
    assert!(sc.list_sandboxes().is_empty());
    let ev = backend.events();
    assert!(matches!(ev.last(), Some(FakeEvent::Destroyed(_))), "{ev:?}");

    // The session's journal: a header, the steps of the turn as they completed (three
    // answers, two rounds of tool results), the turn, the end; it replays to the conversation.
    let journal = report.journal.expect("the session was saved");
    assert!(
        journal.ends_with(format!("state/agent/sessions/{}.jsonl", report.session_id)),
        "{}",
        journal.display()
    );
    let lines: Vec<Value> = std::fs::read_to_string(&journal)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let types: Vec<&str> = lines.iter().map(|l| l["type"].as_str().unwrap()).collect();
    assert_eq!(
        types,
        [
            "session", "step", "step", "step", "step", "step", "turn", "end"
        ]
    );
    assert!(lines[0]["system"].as_str().unwrap().contains("/workspace"));
    assert_eq!(
        lines[0]["spec"]["mounts"],
        json!([{"kind": "primary", "workspace": "site", "guest": "/workspace", "read_only": false}])
    );
    assert_eq!(lines[6]["outcome"], json!({"type": "done"}));
    assert_eq!(lines[6]["timings"]["steps"].as_array().unwrap().len(), 3);
    assert_eq!(lines[7]["totals"]["requests"], 3);
    let stored = sandcrab_agent::store::load(&journal).unwrap();
    assert_eq!(stored.messages[..reqs[2].len()], reqs[2][..]);
    assert_eq!(stored.messages.len(), reqs[2].len() + 1);
    assert_eq!((stored.turns, stored.totals.requests), (1, 3));
}

/// An engine whose executor is a sandbox of the fake backend, already up.
struct Rig {
    engine: EngineHandle,
    events: Events,
    usage_events: u64,
}

async fn rig(sc: &Sandcrab, llm: Arc<dyn LlmClient>, max_turns: u32) -> Rig {
    let sb = sc
        .spawn(SandboxConfig::from_template("base"))
        .await
        .unwrap();
    let tools = anthropic_tools(&sb.tool_definitions());
    let mut cfg = EngineConfig::new(llm, Arc::new(SandboxExecutor::ready(sb)), "sys", tools);
    cfg.max_turns = max_turns;
    let (engine, events) = engine::start(cfg);
    Rig {
        engine,
        events,
        usage_events: 0,
    }
}

impl Rig {
    async fn until(&mut self, stop: impl Fn(&EventKind) -> bool) -> EventKind {
        loop {
            let ev = tokio::time::timeout(Duration::from_secs(20), self.events.recv())
                .await
                .expect("an event before the deadline")
                .expect("the event stream is open");
            if matches!(ev.kind, EventKind::Usage { .. }) {
                self.usage_events += 1;
            }
            if stop(&ev.kind) {
                return ev.kind;
            }
        }
    }

    async fn turn(&mut self, prompt: &str) -> TurnOutcome {
        self.engine.prompt(prompt).unwrap();
        match self
            .until(|k| matches!(k, EventKind::TurnFinished { .. }))
            .await
        {
            EventKind::TurnFinished { outcome, .. } => outcome,
            _ => unreachable!(),
        }
    }

    async fn history(&self) -> Vec<Value> {
        self.engine.history().await.unwrap()
    }

    /// Close: the engine destroys the sandbox it owns.
    async fn close(mut self, sc: &Sandcrab) {
        self.engine.close().unwrap();
        let closed = self.until(|k| matches!(k, EventKind::Closed { .. })).await;
        assert!(
            matches!(
                closed,
                EventKind::Closed {
                    sandbox: Some(_),
                    destroy_error: None
                }
            ),
            "{closed:?}"
        );
        assert!(sc.list_sandboxes().is_empty());
    }
}

#[tokio::test]
async fn invalid_unknown_truncated_and_refused_calls() {
    let dir = tempfile::tempdir().unwrap();
    let (sc, _b) = setup(dir.path());
    let mut bad_json = reply(vec![tool_use("t1", "bash", json!({}))], "tool_use");
    bad_json
        .invalid_tool_inputs
        .insert("t1".into(), "{\"command\": \"ls".into());
    let mut refusal = reply(
        vec![tool_use("t5", "bash", json!({"command": "x"}))],
        "refusal",
    );
    refusal.stop_details = Some(json!({"type": "refusal", "category": "cyber"}));
    let llm = Arc::new(ScriptedLlm::new(vec![
        bad_json,
        reply(vec![tool_use("t2", "rm_rf", json!({}))], "tool_use"),
        reply(
            vec![tool_use("t3", "bash", json!({"command": "cat > big"}))],
            "max_tokens",
        ),
        reply(vec![text("partial")], "max_tokens"),
        refusal,
    ]));
    let mut r = rig(&sc, llm.clone(), 100).await;
    assert_eq!(r.turn("go").await, TurnOutcome::Refused);
    let reqs = llm.requests();
    assert_eq!(reqs.len(), 5);

    let res = last_user_blocks(&reqs[1]);
    assert_eq!(res[0]["is_error"], true);
    assert_eq!(result_json(&res[0])["error"]["code"], "INVALID_JSON");

    let res = last_user_blocks(&reqs[2]);
    assert_eq!(result_json(&res[0])["error"]["code"], "unknown_tool");

    let res = last_user_blocks(&reqs[3]);
    assert_eq!(result_json(&res[0])["error"]["code"], "max_tokens");

    // max_tokens without a tool call → a "continue" user message
    let last = reqs[4].last().unwrap();
    assert_eq!(last["role"], "user");
    assert!(last["content"].as_str().unwrap().contains("max_tokens"));

    // refusal: tool not run, but still answered so the history stays valid
    let res = last_user_blocks(&r.history().await);
    assert_eq!(res[0]["tool_use_id"], "t5");
    assert_eq!(result_json(&res[0])["error"]["code"], "refused");
    assert_eq!(r.usage_events, 5);
    r.close(&sc).await;
}

#[tokio::test]
async fn max_turns_and_reset() {
    let dir = tempfile::tempdir().unwrap();
    let (sc, _b) = setup(dir.path());
    let looping: Vec<Response> = (0..3)
        .map(|i| {
            reply(
                vec![tool_use(
                    &format!("t{i}"),
                    "bash",
                    json!({"command": "true"}),
                )],
                "tool_use",
            )
        })
        .collect();
    let llm = Arc::new(ScriptedLlm::new(looping));
    let mut r = rig(&sc, llm.clone(), 2).await;
    assert_eq!(r.turn("loop").await, TurnOutcome::MaxTurns);
    assert_eq!(llm.requests().len(), 2);
    assert!(!r.history().await.is_empty());
    r.engine.reset().unwrap();
    r.until(|k| matches!(k, EventKind::HistoryReset)).await;
    assert!(r.history().await.is_empty());
    r.close(&sc).await;
}

#[tokio::test]
async fn api_failure_ends_the_turn() {
    let dir = tempfile::tempdir().unwrap();
    let (sc, _b) = setup(dir.path());
    let llm = Arc::new(ScriptedLlm::new(vec![])); // exhausted → error
    let opts = SessionOptions {
        template: "base".into(),
        max_turns: 3,
        prompt: Some("x".into()),
        quiet: true,
        ..SessionOptions::default()
    };
    let report = run_session(&sc, llm, opts, &Interrupt::default())
        .await
        .unwrap();
    assert_eq!(report.exit_code, 1);
    assert!(matches!(report.outcome, Some(TurnOutcome::Failed(_))));
    assert!(sc.list_sandboxes().is_empty());
}

/// Ctrl-C during a one-shot task cancels the turn; the session still tears down.
#[tokio::test]
async fn ctrl_c_interrupts_a_one_shot_session() {
    let dir = tempfile::tempdir().unwrap();
    let (sc, _b) = setup(dir.path());
    // The model takes a minute to answer; the interrupt arrives long before.
    let llm = Arc::new(
        ScriptedLlm::new(vec![reply(vec![text("late")], "end_turn")])
            .with_delay(Duration::from_secs(60)),
    );
    let opts = SessionOptions {
        template: "base".into(),
        max_turns: 3,
        prompt: Some("x".into()),
        quiet: true,
        ..SessionOptions::default()
    };
    let intr = Interrupt::default();
    let i2 = intr.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(50)).await;
        i2.trigger();
    });
    let report = tokio::time::timeout(Duration::from_secs(20), run_session(&sc, llm, opts, &intr))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(report.exit_code, 130);
    assert_eq!(report.outcome, Some(TurnOutcome::Interrupted));
    assert!(sc.list_sandboxes().is_empty());
}

/// A sandbox that cannot be spawned fails the session with the spawn error, even though the
/// model request was already under way.
#[tokio::test]
async fn a_failed_spawn_fails_the_session() {
    let dir = tempfile::tempdir().unwrap();
    let (sc, _b) = setup(dir.path());
    let llm = Arc::new(
        ScriptedLlm::new(vec![reply(vec![text("late")], "end_turn")])
            .with_delay(Duration::from_secs(60)),
    );
    let opts = SessionOptions {
        template: "no-such-template".into(),
        max_turns: 3,
        prompt: Some("x".into()),
        // An explicit cwd: without one the session waits for the sandbox to learn it.
        cwd: Some("/workspace".into()),
        quiet: true,
        ..SessionOptions::default()
    };
    let err = tokio::time::timeout(
        Duration::from_secs(20),
        run_session(&sc, llm.clone(), opts, &Interrupt::default()),
    )
    .await
    .unwrap()
    .unwrap_err();
    let msg = format!("{err:#}");
    assert!(
        msg.starts_with("spawning a `no-such-template` sandbox: "),
        "{msg}"
    );
    assert_eq!(llm.requests().len(), 1, "the request did not wait");
    assert!(sc.list_sandboxes().is_empty());
}

/// Two mounts on one guest path are refused before anything is spawned.
#[tokio::test]
async fn duplicate_guest_paths_are_refused_up_front() {
    let dir = tempfile::tempdir().unwrap();
    let (sc, backend) = setup(dir.path());
    let host = dir.path().join("repo");
    std::fs::create_dir_all(&host).unwrap();
    let opts = SessionOptions {
        workspace: Some("site".into()),
        template: "base".into(),
        host_mounts: vec![sandcrab_agent::cli::HostMount {
            host: host.clone(),
            guest: "/workspace".into(),
            mode: sandcrab_sdk::MountMode::ReadOnly,
        }],
        prompt: Some("x".into()),
        quiet: true,
        ..SessionOptions::default()
    };
    let llm = Arc::new(ScriptedLlm::new(Vec::new()));
    let err = run_session(&sc, llm.clone(), opts, &Interrupt::default())
        .await
        .unwrap_err()
        .to_string();
    assert!(
        err.starts_with("two mounts target `/workspace`: workspace `site` and host directory "),
        "{err}"
    );
    assert!(llm.requests().is_empty());
    assert!(backend.events().is_empty(), "nothing was spawned");
}

/// A turn the API rejects (HTTP 400) is rolled back, so the REPL keeps working.
#[tokio::test]
async fn rejected_turn_is_rolled_back_and_the_next_turn_works() {
    let dir = tempfile::tempdir().unwrap();
    let (sc, _b) = setup(dir.path());
    let llm = Arc::new(ScriptedLlm::with_results(vec![
        Ok(reply(vec![text("ok")], "end_turn")),
        Ok(reply(
            vec![tool_use("t1", "bash", json!({"command": "ls"}))],
            "tool_use",
        )),
        Err(bad_request(
            "messages.3: something about this request is invalid",
        )),
        Ok(reply(vec![text("fine")], "end_turn")),
    ]));
    let mut r = rig(&sc, llm.clone(), 100).await;
    assert_eq!(r.turn("first").await, TurnOutcome::Done);
    let kept = r.history().await;
    assert_eq!(kept.len(), 2);

    let out = r.turn("second").await;
    assert!(
        matches!(out, TurnOutcome::Failed(ref m) if m.contains("HTTP 400")),
        "{out:?}"
    );
    assert_eq!(r.history().await, kept, "the failed turn is gone");

    assert_eq!(r.turn("third").await, TurnOutcome::Done);
    let reqs = llm.requests();
    assert_eq!(reqs.len(), 4);
    assert_eq!(reqs[3].len(), 3);
    assert_eq!(reqs[3][..2], kept[..]);
    assert_eq!(reqs[3][2]["content"], "third");
    r.close(&sc).await;
}

/// Transient failures (retries exhausted) keep the turn: the history is still valid.
#[tokio::test]
async fn transient_failure_keeps_the_history() {
    let dir = tempfile::tempdir().unwrap();
    let (sc, _b) = setup(dir.path());
    let llm = Arc::new(ScriptedLlm::with_results(vec![
        Err(LlmError::Transport("connection reset".into())),
        Ok(reply(vec![text("ok")], "end_turn")),
    ]));
    let mut r = rig(&sc, llm.clone(), 100).await;
    assert!(matches!(r.turn("a").await, TurnOutcome::Failed(_)));
    assert_eq!(r.history().await.len(), 1);
    assert_eq!(r.turn("b").await, TurnOutcome::Done);
    assert_eq!(llm.requests()[1].len(), 2);
    r.close(&sc).await;
}

/// Poll until `done` holds (the mock `crabd` works on its own tasks).
async fn eventually(what: &str, done: impl Fn() -> bool) {
    for _ in 0..500 {
        if done() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("never happened: {what}");
}

/// `bash` runs as a `process.open` program of the same `crabd`: a cancel is a
/// `process.cancel` there, and a dropped call closes the program's connection.
#[tokio::test]
async fn a_cancelled_bash_is_cancelled_in_the_sandbox_and_a_dropped_one_is_closed() {
    let dir = tempfile::tempdir().unwrap();
    let (sc, backend) = setup(dir.path());
    let sb = sc
        .spawn(SandboxConfig::from_template("base"))
        .await
        .unwrap();
    let mock = backend.mock_of(sb.id()).unwrap();
    let exec = Arc::new(SandboxExecutor::ready(sb));
    let slow = json!({"command": "sleep:60000:x"});

    // The result format of the tool, from a program.
    let out = exec
        .dispatch("bash", json!({"command": "echo hi"}), CancelToken::never())
        .await
        .unwrap();
    assert_eq!(out["stdout"], "echo hi");
    assert_eq!(out["exit_code"], 0);
    assert_eq!(out["timed_out"], false);
    assert!(out.get("cancelled").is_none(), "{out}");
    assert_eq!(mock.processes.opened.load(Ordering::SeqCst), 1);

    let source = CancelSource::new();
    let call = {
        let (exec, token, input) = (exec.clone(), source.token(), slow.clone());
        tokio::spawn(async move { exec.dispatch("bash", input, token).await })
    };
    eventually("the program runs", || mock.processes.live() == 1).await;
    source.cancel();
    let out = tokio::time::timeout(Duration::from_secs(10), call)
        .await
        .expect("a cancelled call returns")
        .unwrap()
        .unwrap();
    assert_eq!(out["cancelled"], true, "{out}");
    assert_eq!(out["exit_code"], Value::Null);
    assert_eq!(out["signal"], 15);
    assert_eq!(mock.processes.cancels.load(Ordering::SeqCst), 1);
    assert_eq!(mock.processes.live(), 0);
    assert_eq!(mock.processes.closed_by_host.load(Ordering::SeqCst), 0);

    // Dropped without a cancel (the engine stopped waiting): the connection closes, which
    // is what makes `crabd` stop the program.
    let call = {
        let (exec, input) = (exec.clone(), slow);
        tokio::spawn(async move { exec.dispatch("bash", input, CancelToken::never()).await })
    };
    eventually("the second program runs", || mock.processes.live() == 1).await;
    call.abort();
    eventually("its connection is closed", || {
        mock.processes.closed_by_host.load(Ordering::SeqCst) == 1
    })
    .await;
    assert_eq!(mock.processes.cancels.load(Ordering::SeqCst), 1);

    assert!(exec.close().await.unwrap().is_some());
    assert!(sc.list_sandboxes().is_empty());
}

/// A close that gives up on a spawn in flight does not leak the sandbox: it is destroyed
/// when it arrives.
#[tokio::test]
async fn closing_while_the_sandbox_starts_destroys_it_when_it_arrives() {
    let dir = tempfile::tempdir().unwrap();
    let (sc, _backend) = setup(dir.path());
    let (slot, mut exec) = SandboxExecutor::pending();
    exec.close_wait = Duration::from_millis(50);
    let started = std::time::Instant::now();
    let e = exec.close().await.unwrap_err();
    assert!(e.contains("still starting"), "{e}");
    assert!(started.elapsed() < Duration::from_secs(5));

    let sb = sc
        .spawn(SandboxConfig::from_template("base"))
        .await
        .unwrap();
    assert_eq!(sc.list_sandboxes().len(), 1);
    slot.fulfil(Ok(sb));
    assert!(exec.ready().await.is_err());
    eventually("the late sandbox is destroyed", || {
        sc.list_sandboxes().is_empty()
    })
    .await;
    // Nothing runs on a closed executor.
    let e = exec
        .dispatch("bash", json!({"command": "ls"}), CancelToken::never())
        .await
        .unwrap_err();
    assert!(e.fatal, "{e:?}");
    sc.shutdown().await.unwrap();
}

// ---- A lazy executor: spawned by the first call, stopped idle, spawned again (#72) ----

/// Spawns `base` sandboxes on the fake backend: counts them, can hold each spawn until a
/// permit of `gate` is given, and can fail the first ones.
struct Spawner {
    sc: Arc<Sandcrab>,
    spawned: std::sync::Mutex<Vec<sandcrab_sdk::SandboxId>>,
    asked: std::sync::atomic::AtomicUsize,
    gate: Option<Arc<tokio::sync::Semaphore>>,
    fail_first: std::sync::atomic::AtomicUsize,
}

impl Spawner {
    fn new(sc: Arc<Sandcrab>) -> Self {
        Self {
            sc,
            spawned: std::sync::Mutex::default(),
            asked: 0.into(),
            gate: None,
            fail_first: 0.into(),
        }
    }

    fn asked(&self) -> usize {
        self.asked.load(Ordering::SeqCst)
    }

    fn spawned(&self) -> Vec<sandcrab_sdk::SandboxId> {
        self.spawned.lock().unwrap().clone()
    }
}

#[async_trait::async_trait]
impl engine::SandboxSpawner for Spawner {
    async fn spawn(&self) -> Result<sandcrab_sdk::Sandbox, String> {
        self.asked.fetch_add(1, Ordering::SeqCst);
        if let Some(gate) = &self.gate {
            gate.acquire().await.unwrap().forget();
        }
        if self.fail_first.load(Ordering::SeqCst) > 0 {
            self.fail_first.fetch_sub(1, Ordering::SeqCst);
            return Err("no capacity".into());
        }
        let sb = self
            .sc
            .spawn(SandboxConfig::from_template("base"))
            .await
            .map_err(|e| e.to_string())?;
        self.spawned.lock().unwrap().push(sb.id());
        Ok(sb)
    }
}

/// Calls that arrive while the sandbox starts share that one spawn.
#[tokio::test]
async fn a_lazy_executor_spawns_once_for_calls_that_wait_together() {
    let dir = tempfile::tempdir().unwrap();
    let (sc, _backend) = setup(dir.path());
    let sc = Arc::new(sc);
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    let spawner = Arc::new(Spawner {
        gate: Some(gate.clone()),
        ..Spawner::new(sc.clone())
    });
    let exec = Arc::new(SandboxExecutor::lazy(spawner.clone()));
    assert!(exec.is_lazy());
    assert_eq!(spawner.asked(), 0, "nothing is spawned up front");
    let waiters: Vec<_> = (0..3)
        .map(|_| {
            let exec = exec.clone();
            tokio::spawn(async move { exec.ready().await })
        })
        .collect();
    // On this one-thread runtime the waiters, and the spawn task they started, run up to
    // their waits before this goes on.
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
    assert_eq!(spawner.asked(), 1);
    // Enough permits for every waiter to have spawned its own.
    gate.add_permits(3);
    let mut ids = Vec::new();
    for w in waiters {
        ids.push(w.await.unwrap().unwrap().id);
    }
    assert_eq!(spawner.asked(), 1);
    assert_eq!(sc.list_sandboxes().len(), 1);
    assert!(ids.iter().all(|id| *id == ids[0]), "{ids:?}");
    assert_eq!(exec.close().await.unwrap(), Some(ids[0].clone()));
    assert!(sc.list_sandboxes().is_empty());
}

/// Stopped while idle, the executor starts a new sandbox for the next call, and `bash`
/// reads that sandbox's own environment.
#[tokio::test]
async fn a_lazy_executor_stops_idle_and_starts_a_fresh_sandbox() {
    let dir = tempfile::tempdir().unwrap();
    let (sc, backend) = setup(dir.path());
    let sc = Arc::new(sc);
    let spawner = Arc::new(Spawner::new(sc.clone()));
    let exec = SandboxExecutor::lazy(spawner.clone());
    assert_eq!(
        exec.stop_idle().await,
        Ok(engine::IdleStop::Nothing),
        "cold: nothing to stop"
    );
    assert_eq!(spawner.asked(), 0);

    let bash = |c: &str| json!({"command": c});
    let out = exec
        .dispatch("bash", bash("echo one"), CancelToken::never())
        .await
        .unwrap();
    assert_eq!(out["stdout"], "echo one");
    exec.dispatch("bash", bash("echo two"), CancelToken::never())
        .await
        .unwrap();
    let first = spawner.spawned()[0];
    let mock1 = backend.mock_of(first).unwrap();
    // `env -0`, once for the sandbox; the commands are programs.
    assert_eq!(mock1.tool_calls.load(Ordering::SeqCst), 1);
    assert_eq!(mock1.processes.opened.load(Ordering::SeqCst), 2);

    assert_eq!(
        exec.stop_idle().await,
        Ok(engine::IdleStop::Stopped(first.to_string()))
    );
    assert!(sc.list_sandboxes().is_empty());
    assert_eq!(exec.stop_idle().await, Ok(engine::IdleStop::Nothing));

    let info = exec.ready().await.unwrap();
    let out = exec
        .dispatch("bash", bash("echo three"), CancelToken::never())
        .await
        .unwrap();
    assert_eq!(out["stdout"], "echo three");
    assert_eq!(spawner.asked(), 2);
    let second = spawner.spawned()[1];
    assert_ne!(first, second);
    assert_eq!(info.id, second.to_string());
    // The new sandbox's environment was read from it, not kept from the first one (the
    // fake backend's sandboxes share their call counter: one more `env -0`).
    let mock2 = backend.mock_of(second).unwrap();
    assert_eq!(mock2.tool_calls.load(Ordering::SeqCst), 2);
    assert_eq!(mock2.processes.opened.load(Ordering::SeqCst), 1);

    assert_eq!(exec.close().await, Ok(Some(second.to_string())));
    assert!(sc.list_sandboxes().is_empty());
}

/// A failed spawn leaves the executor cold: the next call tries again.
#[tokio::test]
async fn a_failed_lazy_spawn_is_tried_again_by_the_next_call() {
    let dir = tempfile::tempdir().unwrap();
    let (sc, _backend) = setup(dir.path());
    let spawner = Arc::new(Spawner {
        fail_first: 1.into(),
        ..Spawner::new(Arc::new(sc))
    });
    let exec = SandboxExecutor::lazy(spawner.clone());
    assert_eq!(exec.ready().await, Err("no capacity".into()));
    let e = exec
        .dispatch("bash", json!({"command": "ls"}), CancelToken::never())
        .await
        .unwrap();
    assert_eq!(e["stdout"], "ls");
    assert_eq!(spawner.asked(), 2);
    assert!(exec.close().await.unwrap().is_some());
}

/// Closed cold, nothing is spawned, then or later; closed while it starts, the sandbox is
/// destroyed when it arrives.
#[tokio::test]
async fn closing_a_lazy_executor_spawns_nothing_and_leaks_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let (sc, _backend) = setup(dir.path());
    let sc = Arc::new(sc);
    let spawner = Arc::new(Spawner::new(sc.clone()));
    let exec = SandboxExecutor::lazy(spawner.clone());
    assert_eq!(exec.close().await, Ok(None));
    assert_eq!(exec.ready().await, Err("the session is closed".into()));
    let e = exec
        .dispatch("bash", json!({"command": "ls"}), CancelToken::never())
        .await
        .unwrap_err();
    assert!(e.fatal, "{e:?}");
    assert_eq!(exec.stop_idle().await, Ok(engine::IdleStop::Nothing));
    assert_eq!(spawner.asked(), 0);

    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    let spawner = Arc::new(Spawner {
        gate: Some(gate.clone()),
        ..Spawner::new(sc.clone())
    });
    let mut exec = SandboxExecutor::lazy(spawner.clone());
    exec.close_wait = Duration::from_millis(50);
    let exec = Arc::new(exec);
    let waiter = {
        let exec = exec.clone();
        tokio::spawn(async move { exec.ready().await })
    };
    eventually("the spawn started", || spawner.asked() == 1).await;
    let e = exec.close().await.unwrap_err();
    assert!(e.contains("still starting"), "{e}");
    gate.add_permits(1);
    assert!(waiter.await.unwrap().is_err());
    eventually("the late sandbox is destroyed", || {
        spawner.spawned().len() == 1 && sc.list_sandboxes().is_empty()
    })
    .await;
    assert!(exec.ready().await.is_err());
}

/// Stopped idle while a spawn is still in flight past `close_wait`: nothing is stopped and
/// the executor says so; the spawn comes up, and the next idle stop destroys it.
#[tokio::test]
async fn an_idle_stop_keeps_a_spawn_in_flight_for_the_next_one() {
    let dir = tempfile::tempdir().unwrap();
    let (sc, _backend) = setup(dir.path());
    let sc = Arc::new(sc);
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    let spawner = Arc::new(Spawner {
        gate: Some(gate.clone()),
        ..Spawner::new(sc.clone())
    });
    let mut exec = SandboxExecutor::lazy(spawner.clone());
    exec.close_wait = Duration::from_millis(50);
    let exec = Arc::new(exec);
    // A caller that stops waiting (a cancelled turn): the spawn goes on in its own task.
    let waiter = {
        let exec = exec.clone();
        tokio::spawn(async move { exec.ready().await })
    };
    eventually("the spawn started", || spawner.asked() == 1).await;
    waiter.abort();
    assert_eq!(exec.stop_idle().await, Ok(engine::IdleStop::Starting));
    gate.add_permits(1);
    eventually("the spawn finished", || sc.list_sandboxes().len() == 1).await;
    let id = spawner.spawned()[0];
    assert_eq!(
        exec.stop_idle().await,
        Ok(engine::IdleStop::Stopped(id.to_string()))
    );
    assert!(sc.list_sandboxes().is_empty());
    assert_eq!(spawner.asked(), 1);
    assert_eq!(exec.close().await, Ok(None));
}
