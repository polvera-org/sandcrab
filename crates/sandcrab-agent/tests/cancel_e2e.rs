//! Cancellation and exit paths against a real Docker sandbox (real `crabd`): a cancelled turn
//! stops the command's whole process tree in the guest within the engine's bound, `bash`
//! through the process API answers like the `bash` tool, and no exit path of `sandcrab-agent`
//! leaves a container behind. Needs Docker, the template image and a musl crabd:
//!
//! ```sh
//! cargo test -p sandcrab-agent --test cancel_e2e -- --ignored --nocapture --test-threads 1
//! ```
//!
//! Env: `SANDCRAB_CRABD` (as in `docker_e2e`), `SANDCRAB_AGENT_CANCEL_RUNS` (cancels measured
//! per series, default 10). The tests compare the set of Docker containers before and
//! after, so nothing else should create Sandcrab containers on the host meanwhile (run
//! them one at a time, and under the e2e lock on a shared host).
#![cfg(feature = "docker")]

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};

use sandcrab_agent::engine::{
    self, CancelToken, DEFAULT_CANCEL_WAIT, DEFAULT_CLOSE_WAIT, EngineConfig, EngineHandle,
    EventKind, Events, InFlight, SandboxExecutor, ToolExecutor, TurnOutcome,
};
use sandcrab_agent::llm::fake::{ScriptedLlm, reply, tool_use};
use sandcrab_agent::session::TERMINATE_BOUND;
use sandcrab_sdk::{DockerConfig, SandboxConfig, Sandcrab};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const DEADLINE: Duration = Duration::from_secs(60);

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn crabd_path() -> PathBuf {
    let crabd = match std::env::var_os("SANDCRAB_CRABD").filter(|v| !v.is_empty()) {
        Some(p) => PathBuf::from(p),
        None => sandcrab_core::crabd_build_path(&repo_root()),
    };
    assert!(crabd.is_file(), "crabd not found at {}", crabd.display());
    crabd
}

fn sandcrab(state: &Path) -> Sandcrab {
    Sandcrab::builder()
        .state_dir(state)
        .templates_dir(repo_root().join("templates"))
        .docker(DockerConfig {
            crabd_path: crabd_path(),
            ..DockerConfig::default()
        })
        .build()
        .unwrap()
}

/// Names of all Docker containers, running or not.
fn containers() -> BTreeSet<String> {
    let out = std::process::Command::new("docker")
        .args(["ps", "-a", "--format", "{{.Names}}"])
        .output()
        .expect("docker ps");
    assert!(out.status.success(), "docker ps failed");
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::to_owned)
        .collect()
}

/// Containers that exist now and did not exist `before`.
fn new_containers(before: &BTreeSet<String>) -> Vec<String> {
    containers().difference(before).cloned().collect()
}

/// A command with three kinds of descendants: a background job in `bash`'s process group, a
/// `setsid` child outside it, and a foreground `sleep 300`. Both loops write a heartbeat.
const WORK: &str = "(while :; do date +%s%N > /tmp/hb; sleep 0.1; done) & \
    setsid sh -c 'while :; do date +%s%N > /tmp/hb2; sleep 0.1; done' & \
    echo started; sleep 300";
/// The same, with every process ignoring `SIGTERM`: only the forced kill ends it.
const STUBBORN: &str = "trap '' TERM; (while :; do date +%s%N > /tmp/hb; sleep 0.1; done) & \
    setsid sh -c 'trap \"\" TERM; while :; do date +%s%N > /tmp/hb2; sleep 0.1; done' & \
    echo started; sleep 300";
/// Whether the heartbeats still move, and how many processes have `sleep 300` in their
/// command line (the probe's own does not match the pattern).
const PROBE: &str = "a=$(cat /tmp/hb); a2=$(cat /tmp/hb2); sleep 0.5; \
    b=$(cat /tmp/hb); b2=$(cat /tmp/hb2); \
    n=$(for p in /proc/[0-9]*; do tr '\\0' ' ' < $p/cmdline 2>/dev/null; echo; done \
        | grep -c 'sleep 30[0]'); \
    [ \"$a\" = \"$b\" ] && g=stopped || g=alive; \
    [ \"$a2\" = \"$b2\" ] && s=stopped || s=alive; \
    echo \"group=$g setsid=$s sleep300=$n\"";

async fn probe(exec: &SandboxExecutor) -> String {
    let out = exec
        .dispatch("bash", json!({"command": PROBE}), CancelToken::never())
        .await
        .unwrap();
    out["stdout"].as_str().unwrap_or_default().trim().to_owned()
}

async fn until(events: &mut Events, stop: impl Fn(&EventKind) -> bool) -> EventKind {
    loop {
        let ev = tokio::time::timeout(DEADLINE, events.recv())
            .await
            .expect("an event before the deadline")
            .expect("the event stream is open");
        if stop(&ev.kind) {
            return ev.kind;
        }
    }
}

fn bash_calls(command: &str, n: usize) -> Arc<ScriptedLlm> {
    Arc::new(ScriptedLlm::new(
        (0..n)
            .map(|i| {
                reply(
                    vec![tool_use(
                        &format!("b{i}"),
                        "bash",
                        json!({"command": command, "timeout_ms": 600_000}),
                    )],
                    "tool_use",
                )
            })
            .collect(),
    ))
}

/// Start a turn whose `bash` runs `command`, wait until its tree is up, cancel, and check
/// from a second tool call that nothing of it is left. Returns the time from the cancel to
/// `TurnFinished` (which, with nothing unconfirmed, is `crabd`'s word that the tree is gone).
async fn cancel_one(
    engine: &EngineHandle,
    events: &mut Events,
    exec: &SandboxExecutor,
    run: usize,
) -> Duration {
    engine.prompt("go").unwrap();
    until(events, |k| matches!(k, EventKind::ToolCallStarted { .. })).await;
    // The tree is up and both heartbeats move.
    let mut before = String::new();
    for _ in 0..50 {
        before = probe(exec).await;
        if before == "group=alive setsid=alive sleep300=2" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(before, "group=alive setsid=alive sleep300=2", "run {run}");

    let cancelled = Instant::now();
    engine.cancel().unwrap();
    let finished = until(events, |k| matches!(k, EventKind::TurnFinished { .. })).await;
    let took = cancelled.elapsed();
    let EventKind::TurnFinished {
        outcome, in_flight, ..
    } = finished
    else {
        unreachable!()
    };
    assert_eq!(outcome, TurnOutcome::Interrupted, "run {run}");
    assert_eq!(
        in_flight,
        Some(InFlight::Tools {
            step: 1,
            running: vec![(format!("b{run}"), "bash".into())],
            unconfirmed: Vec::new(),
        }),
        "run {run}: the guest confirmed the stop"
    );
    assert!(
        took < DEFAULT_CANCEL_WAIT,
        "run {run}: {took:?} from cancel to turn finished"
    );
    // The tree is gone: the group, the `setsid` child and the `sleep`.
    assert_eq!(
        probe(exec).await,
        "group=stopped setsid=stopped sleep300=0",
        "run {run}, {:?} after the cancel",
        cancelled.elapsed()
    );
    // The result is the command's real partial output, marked as cancelled.
    let history = engine.history().await.unwrap();
    let block = &history.last().unwrap()["content"][0];
    let result: Value = serde_json::from_str(block["content"].as_str().unwrap()).unwrap();
    assert_eq!(result["cancelled"], true, "{result}");
    assert_eq!(result["stdout"], "started\n", "{result}");
    assert_eq!(result["exit_code"], Value::Null, "{result}");
    assert!(
        result["note"].as_str().unwrap().contains("were stopped"),
        "{result}"
    );
    took
}

fn summary(label: &str, mut times: Vec<Duration>) {
    times.sort();
    eprintln!(
        "CANCEL-TO-TREE-GONE {label}: n={} p50={:?} max={:?} all={times:?}",
        times.len(),
        times[times.len() / 2],
        times[times.len() - 1],
    );
}

#[tokio::test]
#[ignore = "needs Docker, template images and a musl crabd"]
async fn a_cancelled_turn_stops_the_whole_bash_tree_in_the_sandbox() {
    let runs: usize = std::env::var("SANDCRAB_AGENT_CANCEL_RUNS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(10);
    let before = containers();
    let dir = tempfile::tempdir().unwrap();
    let sc = sandcrab(&dir.path().join("state"));
    for (label, command) in [("SIGTERM is enough", WORK), ("SIGKILL is needed", STUBBORN)] {
        let sb = sc
            .spawn(SandboxConfig::from_template("base"))
            .await
            .unwrap();
        let exec = Arc::new(SandboxExecutor::ready(sb));
        let llm = bash_calls(command, runs);
        let (engine, mut events) =
            engine::start(EngineConfig::new(llm, exec.clone(), "sys", Vec::new()));
        let mut times = Vec::new();
        for run in 0..runs {
            times.push(cancel_one(&engine, &mut events, &exec, run).await);
        }
        summary(label, times);
        engine.close().unwrap();
        until(&mut events, |k| matches!(k, EventKind::Closed { .. })).await;
    }
    sc.shutdown().await.unwrap();
    assert_eq!(new_containers(&before), Vec::<String>::new());
}

/// `bash` through the process API returns what the `bash` tool returns, for the same input.
#[tokio::test]
#[ignore = "needs Docker, template images and a musl crabd"]
async fn bash_through_the_process_api_answers_like_the_bash_tool() {
    let dir = tempfile::tempdir().unwrap();
    let sc = sandcrab(&dir.path().join("state"));
    let config =
        || SandboxConfig::from_template("base").env("CANCEL_E2E", "from the sandbox config");
    // Two sandboxes of one template and config: one answers through the tool call, one
    // through the executor.
    let tool = sc.spawn(config()).await.unwrap();
    let exec = SandboxExecutor::ready(sc.spawn(config()).await.unwrap());
    let cases = [
        json!({"command": "echo out; echo err >&2; exit 3"}),
        json!({"command": "printf 'a\\0b\\377c'; printf '\\303' >&2"}),
        // The whole environment, but for what names the sandbox itself.
        json!({"command": "env | grep -v '^HOSTNAME=' | sort; echo \"$FOO|$CANCEL_E2E|$SHLVL|$PWD|$0\"",
               "env": {"FOO": "bar baz", "PATH": "/usr/bin:/bin"}}),
        json!({"command": "pwd; ulimit -c; ulimit -n; umask; id -u; cat; echo $?"}),
        json!({"command": "pwd", "cwd": "sub/../."}),
        json!({"command": "pwd", "cwd": "/tmp/../usr"}),
        json!({"command": "pwd", "cwd": "nope"}),
        json!({"command": "pwd", "cwd": "/etc/passwd"}),
        // Truncation: head and tail kept, per stream.
        json!({"command": "seq 1 20000; seq 1 9000 >&2"}),
        json!({"command": "head -c 32768 /dev/zero | tr '\\0' x"}),
        json!({"command": "head -c 32769 /dev/zero | tr '\\0' x"}),
        json!({"command": "kill -9 $$"}),
        json!({"command": "echo before; sleep 30; echo after", "timeout_ms": 400}),
        json!({"command": "trap '' TERM; echo before; sleep 30", "timeout_ms": 400}),
        // Run to completion: what is left in the background is stopped.
        json!({"command": "sleep 30 & echo done"}),
        // Refused before anything runs.
        json!({}),
        json!({"command": "ls", "bogus": 1}),
        json!({"command": 7}),
    ];
    for input in cases {
        let started = Instant::now();
        let mut expected = tool.tool_dispatch("bash", input.clone()).await.unwrap();
        let tool_took = started.elapsed();
        let started = Instant::now();
        let mut got = exec
            .dispatch("bash", input.clone(), CancelToken::never())
            .await
            .unwrap();
        let took = started.elapsed();
        for v in [&mut expected, &mut got] {
            if let Some(ms) = v.get_mut("duration_ms") {
                assert!(ms.is_u64(), "{v}");
                *ms = json!(0);
            }
        }
        assert_eq!(got, expected, "input {input}");
        assert!(
            took < tool_took + Duration::from_secs(3),
            "input {input}: {took:?} against {tool_took:?}"
        );
    }
    drop(tool);
    exec.close().await.unwrap();
    sc.shutdown().await.unwrap();
}

/// `Close` with a command running: the sandbox is destroyed within the executor's bound.
#[tokio::test]
#[ignore = "needs Docker, template images and a musl crabd"]
async fn closing_a_session_with_a_command_running_destroys_the_sandbox_in_time() {
    let before = containers();
    let dir = tempfile::tempdir().unwrap();
    let sc = sandcrab(&dir.path().join("state"));
    let sb = sc
        .spawn(SandboxConfig::from_template("base"))
        .await
        .unwrap();
    let id = sb.id().to_string();
    let exec = Arc::new(SandboxExecutor::ready(sb));
    let (engine, mut events) = engine::start(EngineConfig::new(
        bash_calls(WORK, 1),
        exec.clone(),
        "sys",
        Vec::new(),
    ));
    engine.prompt("go").unwrap();
    until(&mut events, |k| {
        matches!(k, EventKind::ToolCallStarted { .. })
    })
    .await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    // Over the `tcp` transport (macOS) a sandbox has a relay container too.
    let mut running = new_containers(&before);
    running.retain(|name| !name.ends_with("-relay"));
    assert_eq!(running.len(), 1);

    let closed_at = Instant::now();
    engine.close().unwrap();
    let closed = until(&mut events, |k| matches!(k, EventKind::Closed { .. })).await;
    let took = closed_at.elapsed();
    eprintln!("CLOSE-TO-DESTROYED with a command running: {took:?}");
    let EventKind::Closed {
        sandbox,
        destroy_error,
    } = closed
    else {
        unreachable!()
    };
    // The engine never waits longer than the bound. A Docker daemon that takes longer than
    // that to stop the container (seen on a busy host) is reported, not waited for: the
    // teardown goes on, and the shutdown of the `Sandcrab` waits for it.
    assert!(
        took < DEFAULT_CLOSE_WAIT + Duration::from_secs(1),
        "{took:?}"
    );
    match destroy_error {
        None => assert_eq!(sandbox, Some(id)),
        Some(e) => assert!(e.contains("still under way"), "{e}"),
    }
    sc.shutdown().await.unwrap();
    assert!(sc.list_sandboxes().is_empty());
    assert_eq!(new_containers(&before), Vec::<String>::new());
}

/// A model endpoint that answers every request with one `bash` tool call running `command`.
async fn fake_model(command: &str) -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let input = json!({"command": command, "timeout_ms": 600_000}).to_string();
    let events = [
        (
            "message_start",
            json!({"type": "message_start", "message": {
            "id": "msg_e2e", "type": "message", "role": "assistant", "model": "fake",
            "content": [], "stop_reason": null, "stop_sequence": null,
            "usage": {"input_tokens": 1, "output_tokens": 1}}}),
        ),
        (
            "content_block_start",
            json!({"type": "content_block_start", "index": 0,
            "content_block": {"type": "tool_use", "id": "toolu_e2e", "name": "bash", "input": {}}}),
        ),
        (
            "content_block_delta",
            json!({"type": "content_block_delta", "index": 0,
            "delta": {"type": "input_json_delta", "partial_json": input}}),
        ),
        (
            "content_block_stop",
            json!({"type": "content_block_stop", "index": 0}),
        ),
        (
            "message_delta",
            json!({"type": "message_delta",
            "delta": {"stop_reason": "tool_use", "stop_sequence": null},
            "usage": {"output_tokens": 9}}),
        ),
        ("message_stop", json!({"type": "message_stop"})),
    ];
    let body: String = events
        .iter()
        .map(|(name, data)| format!("event: {name}\ndata: {data}\n\n"))
        .collect();
    let server = tokio::spawn(async move {
        loop {
            let Ok((mut conn, _)) = listener.accept().await else {
                return;
            };
            let body = body.clone();
            tokio::spawn(async move {
                // Read the whole request (headers, then `content-length` bytes).
                let mut buf = Vec::new();
                let mut chunk = [0u8; 8192];
                loop {
                    let Ok(n) = conn.read(&mut chunk).await else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    let text = String::from_utf8_lossy(&buf).to_ascii_lowercase();
                    let Some(end) = text.find("\r\n\r\n") else {
                        continue;
                    };
                    let length = text[..end]
                        .lines()
                        .find_map(|l| l.strip_prefix("content-length:"))
                        .and_then(|v| v.trim().parse::<usize>().ok())
                        .unwrap_or(0);
                    if buf.len() >= end + 4 + length {
                        break;
                    }
                }
                let head = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\
                            connection: close\r\n\r\n";
                let _ = conn.write_all(head.as_bytes()).await;
                let _ = conn.write_all(body.as_bytes()).await;
                let _ = conn.shutdown().await;
            });
        }
    });
    (url, server)
}

/// A running `sandcrab-agent` and what is needed to check on it.
struct Agent {
    child: tokio::process::Child,
    state: tempfile::TempDir,
    before: BTreeSet<String>,
}

impl Agent {
    /// Start `sandcrab-agent` (the REPL without `prompt`) and wait until its sandbox is up.
    async fn start(model_url: Option<&str>, prompt: Option<&str>) -> Self {
        let before = containers();
        let state = tempfile::tempdir().unwrap();
        let mut cmd = tokio::process::Command::new(env!("CARGO_BIN_EXE_sandcrab-agent"));
        cmd.arg("--state-dir")
            .arg(state.path())
            .arg("--templates-dir")
            .arg(repo_root().join("templates"))
            .arg("--crabd")
            .arg(crabd_path())
            .args([
                "--backend",
                "docker",
                "--template",
                "base",
                "--workspace",
                "e2e",
            ])
            .args(["--provider", "anthropic", "--no-fallback"])
            .args(["--base-url", model_url.unwrap_or("http://127.0.0.1:9")])
            .env("ANTHROPIC_API_KEY", "sk-ant-not-a-key")
            .current_dir(state.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .kill_on_drop(true);
        if let Some(p) = prompt {
            cmd.args(["--prompt", p]);
        }
        let child = cmd.spawn().expect("start sandcrab-agent");
        let me = Self {
            child,
            state,
            before,
        };
        let waited = Instant::now();
        while new_containers(&me.before).is_empty() {
            assert!(waited.elapsed() < DEADLINE, "no sandbox came up");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        me
    }

    fn signal(&self, name: &str) {
        let pid = self.child.id().expect("running").to_string();
        let ok = std::process::Command::new("kill")
            .args([&format!("-{name}"), &pid])
            .status()
            .expect("kill")
            .success();
        assert!(ok, "kill -{name} {pid}");
    }

    /// Wait for the exit; returns the exit code and the time it took. No container may be
    /// left once the process is gone.
    async fn exit(&mut self, what: &str, bound: Duration) -> Option<i32> {
        let asked = Instant::now();
        let status = tokio::time::timeout(DEADLINE, self.child.wait())
            .await
            .unwrap_or_else(|_| panic!("{what}: sandcrab-agent did not exit"))
            .unwrap();
        let took = asked.elapsed();
        eprintln!("EXIT-PATH {what}: exited ({status}) after {took:?}");
        assert!(took < bound, "{what}: {took:?}, bound {bound:?}");
        assert_eq!(
            new_containers(&self.before),
            Vec::<String>::new(),
            "{what}: a container is left"
        );
        status.code()
    }

    /// The session journals written under the state directory, concatenated.
    fn journal(&self) -> String {
        let dir = sandcrab_agent::store::sessions_dir(self.state.path());
        std::fs::read_dir(dir)
            .map(|entries| {
                entries
                    .filter_map(Result::ok)
                    .filter_map(|e| std::fs::read_to_string(e.path()).ok())
                    .collect()
            })
            .unwrap_or_default()
    }
}

/// The time the engine may take to close: a destroy within the executor's bound.
const CLOSE_BOUND: Duration = DEFAULT_CLOSE_WAIT;

#[tokio::test]
#[ignore = "needs Docker, template images and a musl crabd"]
async fn no_exit_path_of_the_agent_leaves_a_container() {
    // End of input in the REPL (stdin is a pipe: no terminal).
    let mut agent = Agent::start(None, None).await;
    drop(agent.child.stdin.take());
    assert_eq!(agent.exit("stdin EOF, idle", CLOSE_BOUND).await, Some(0));

    // SIGTERM while the REPL waits for input that never comes.
    let mut agent = Agent::start(None, None).await;
    agent.signal("TERM");
    assert_eq!(
        agent.exit("SIGTERM, idle", TERMINATE_BOUND).await,
        Some(143)
    );

    // The same two signals and the end of input with a command running in the sandbox.
    let (url, model) = fake_model(WORK).await;
    let running = || async {
        let agent = Agent::start(Some(&url), Some("go")).await;
        // The model answered and `bash` is on its way; give its tree time to start.
        tokio::time::sleep(Duration::from_secs(2)).await;
        agent
    };

    let mut agent = running().await;
    agent.signal("TERM");
    assert_eq!(
        agent
            .exit("SIGTERM, command running", TERMINATE_BOUND)
            .await,
        Some(143)
    );

    // SIGINT cancels the turn (the guest confirms within the cancel wait), then the
    // one-shot session ends and destroys its sandbox.
    let mut agent = running().await;
    agent.signal("INT");
    assert_eq!(
        agent
            .exit("SIGINT, command running", DEFAULT_CANCEL_WAIT + CLOSE_BOUND)
            .await,
        Some(130)
    );
    let journal = agent.journal();
    assert!(journal.contains("\\\"cancelled\\\":true"), "{journal}");
    assert!(!journal.contains("unconfirmed"), "{journal}");

    // A second SIGINT while the first is being honoured does no harm.
    let mut agent = running().await;
    agent.signal("INT");
    agent.signal("INT");
    assert_eq!(
        agent
            .exit(
                "SIGINT twice, command running",
                DEFAULT_CANCEL_WAIT + CLOSE_BOUND
            )
            .await,
        Some(130)
    );
    model.abort();
}
