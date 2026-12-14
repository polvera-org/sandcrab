//! `sandcrab-agent acp` as a host program sees it: the built binary on pipes, a loopback model
//! (the real Anthropic and Chat Completions clients talk to it) and the scripted tool
//! executor (`--fake-executor`). No network, no API key, no sandbox.
#![cfg(unix)]

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

#[path = "support/node_mcp.rs"]
mod node_mcp;

const WAIT: Duration = Duration::from_secs(20);

// ---------------------------------------------------------------- loopback HTTP

/// One HTTP/1.1 request: the head (lower-cased) and the body.
fn read_request(stream: &mut TcpStream) -> Option<(String, Vec<u8>)> {
    let mut buf = Vec::new();
    let mut byte = [0u8; 1];
    while !buf.ends_with(b"\r\n\r\n") {
        if stream.read(&mut byte).ok()? == 0 {
            return None;
        }
        buf.push(byte[0]);
    }
    let head = String::from_utf8_lossy(&buf).to_ascii_lowercase();
    let len = head
        .lines()
        .find_map(|l| l.strip_prefix("content-length:"))
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(0);
    let mut body = vec![0u8; len];
    stream.read_exact(&mut body).ok()?;
    Some((head, body))
}

fn respond(stream: &mut TcpStream, status: &str, headers: &str, body: &str) {
    let _ = write!(
        stream,
        "HTTP/1.1 {status}\r\n{headers}content-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.flush();
}

/// What the loopback model does with one request.
enum Step {
    /// Stream this message.
    Reply(Vec<Value>, &'static str),
    /// Stream this body as it is (a Chat Completions stream).
    Raw(String),
    /// Start a message and never finish it.
    Stall,
    /// Answer with an API error.
    Status(u16, &'static str),
}

fn text(t: &str) -> Value {
    json!({"type": "text", "text": t})
}

fn tool_use(id: &str, name: &str, input: Value) -> Value {
    json!({"type": "tool_use", "id": id, "name": name, "input": input})
}

/// The result of the call `id` in a model request, as the model got it, parsed as JSON.
fn tool_result_json(body: &Value, id: &str) -> Value {
    let block = body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|m| m["content"].as_array())
        .flatten()
        .find(|b| b["type"] == "tool_result" && b["tool_use_id"] == id)
        .unwrap_or_else(|| panic!("no result for {id} in {}", body["messages"]));
    let raw = block["content"]
        .as_str()
        .or_else(|| block["content"][0]["text"].as_str())
        .unwrap();
    serde_json::from_str(raw).unwrap_or_else(|e| panic!("{e}: {raw}"))
}

/// The names a `tool_search` result lists, each checked against the model API name rule.
fn listed_names(result: &Value) -> Vec<String> {
    let names: Vec<String> = result["tools"]
        .as_array()
        .unwrap_or_else(|| panic!("no tools in {result}"))
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_owned())
        .collect();
    for n in &names {
        assert!(
            n.len() <= 64
                && n.chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'),
            "{n}"
        );
    }
    names
}

fn event(v: &Value) -> String {
    format!("event: {}\ndata: {v}\n\n", v["type"].as_str().unwrap())
}

const MESSAGE_START: &str = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"m\",\"model\":\"claude-sonnet-5-5\",\"usage\":{\"input_tokens\":100,\"cache_read_input_tokens\":20,\"output_tokens\":1}}}\n\n";

fn sse(blocks: &[Value], stop: &str) -> String {
    let mut s = MESSAGE_START.to_owned();
    for (i, b) in blocks.iter().enumerate() {
        let (start, delta) = if b["type"] == "text" {
            (
                json!({"type": "text", "text": ""}),
                json!({"type": "text_delta", "text": b["text"]}),
            )
        } else {
            (
                json!({"type": "tool_use", "id": b["id"], "name": b["name"], "input": {}}),
                json!({"type": "input_json_delta", "partial_json": b["input"].to_string()}),
            )
        };
        s += &event(&json!({"type": "content_block_start", "index": i, "content_block": start}));
        s += &event(&json!({"type": "content_block_delta", "index": i, "delta": delta}));
        s += &event(&json!({"type": "content_block_stop", "index": i}));
    }
    s += &event(&json!({
        "type": "message_delta",
        "delta": {"stop_reason": stop},
        "usage": {"output_tokens": 7},
    }));
    s += &event(&json!({"type": "message_stop"}));
    s
}

/// A scripted stand-in for the model API. Records the request bodies.
struct Model {
    url: String,
    bodies: Arc<Mutex<Vec<Value>>>,
    /// The request heads (request line and headers), lower-cased.
    heads: Arc<Mutex<Vec<String>>>,
}

impl Model {
    fn start(steps: Vec<Step>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let bodies: Arc<Mutex<Vec<Value>>> = Arc::default();
        let heads: Arc<Mutex<Vec<String>>> = Arc::default();
        let (seen, seen_heads) = (bodies.clone(), heads.clone());
        let steps = Arc::new(Mutex::new(VecDeque::from(steps)));
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                let (steps, seen, seen_heads) = (steps.clone(), seen.clone(), seen_heads.clone());
                std::thread::spawn(move || {
                    let Some((request_head, body)) = read_request(&mut stream) else {
                        return;
                    };
                    seen_heads.lock().unwrap().push(request_head);
                    seen.lock()
                        .unwrap()
                        .push(serde_json::from_slice(&body).unwrap_or(Value::Null));
                    let step = steps.lock().unwrap().pop_front();
                    let head = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n";
                    match step {
                        Some(Step::Reply(blocks, stop)) => {
                            let _ = stream.write_all(head.as_bytes());
                            let _ = stream.write_all(sse(&blocks, stop).as_bytes());
                        }
                        Some(Step::Raw(body)) => {
                            let _ = stream.write_all(head.as_bytes());
                            let _ = stream.write_all(body.as_bytes());
                        }
                        Some(Step::Stall) => {
                            let _ = stream.write_all(head.as_bytes());
                            let _ = stream.write_all(MESSAGE_START.as_bytes());
                            let _ = stream.flush();
                            // Until the client hangs up.
                            let mut sink = [0u8; 64];
                            while matches!(stream.read(&mut sink), Ok(n) if n > 0) {}
                        }
                        Some(Step::Status(code, kind)) => {
                            let body = json!({"type": "error", "error": {"type": kind, "message": "scripted"}});
                            respond(
                                &mut stream,
                                &format!("{code} Scripted"),
                                "content-type: application/json\r\n",
                                &body.to_string(),
                            );
                        }
                        None => respond(
                            &mut stream,
                            "400 Bad Request",
                            "content-type: application/json\r\n",
                            "{\"type\":\"error\",\"error\":{\"type\":\"invalid_request_error\",\"message\":\"the script is over\"}}",
                        ),
                    }
                });
            }
        });
        Self { url, bodies, heads }
    }

    fn heads(&self) -> Vec<String> {
        self.heads.lock().unwrap().clone()
    }

    fn bodies(&self) -> Vec<Value> {
        self.bodies.lock().unwrap().clone()
    }
}

// ---------------------------------------------------------------- the agent process

struct Agent {
    child: Child,
    stdin: Option<ChildStdin>,
    rx: Receiver<Value>,
    stderr: Arc<Mutex<String>>,
    /// The thread copying stderr into `stderr`. Joined once the process has exited, so a check
    /// on stderr never races the last bytes still in the pipe.
    stderr_reader: Option<JoinHandle<()>>,
    /// Every message received, in order.
    seen: Vec<Value>,
    next_id: u64,
    /// How long an expected message may take.
    wait: Duration,
}

struct Dirs {
    _tmp: tempfile::TempDir,
    root: PathBuf,
}

impl Dirs {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        for d in ["work", "extra", "skills", "state"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        Self { _tmp: tmp, root }
    }

    fn path(&self, name: &str) -> String {
        self.root.join(name).display().to_string()
    }
}

impl Agent {
    fn spawn(dirs: &Dirs, model_url: Option<&str>, key: Option<&str>, args: &[&str]) -> Self {
        let mut env = Vec::new();
        if let Some(url) = model_url {
            env.push(("ANTHROPIC_BASE_URL", url));
        }
        if let Some(key) = key {
            env.push(("ANTHROPIC_API_KEY", key));
        }
        Self::spawn_env(dirs, &env, args)
    }

    /// The agent with exactly `env`, as a host gives it: nothing inherited.
    fn spawn_env(dirs: &Dirs, env: &[(&str, &str)], args: &[&str]) -> Self {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_sandcrab-agent"));
        cmd.env_clear()
            .env("SANDCRAB_HOME", dirs.root.join("state"))
            // Everything the process can log, so the tests see what would leak.
            .env("RUST_LOG", "debug")
            .envs(env.iter().copied())
            .current_dir(dirs.root.join("work"))
            .args(["acp", "--fake-executor"])
            .args(args);
        Self::run(cmd)
    }

    fn run(mut cmd: Command) -> Self {
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd.spawn().unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                let v = serde_json::from_str::<Value>(&line)
                    .unwrap_or_else(|_| json!({"not_json": line}));
                if tx.send(v).is_err() {
                    break;
                }
            }
        });
        let stderr: Arc<Mutex<String>> = Arc::default();
        let (sink, mut err) = (stderr.clone(), child.stderr.take().unwrap());
        let stderr_reader = std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            while let Ok(n) = err.read(&mut buf) {
                if n == 0 {
                    break;
                }
                sink.lock()
                    .unwrap()
                    .push_str(&String::from_utf8_lossy(&buf[..n]));
            }
        });
        Self {
            stdin: child.stdin.take(),
            child,
            rx,
            stderr,
            stderr_reader: Some(stderr_reader),
            seen: Vec::new(),
            wait: WAIT,
            next_id: 0,
        }
    }

    fn send_line(&mut self, line: &str) {
        let stdin = self.stdin.as_mut().unwrap();
        stdin.write_all(line.as_bytes()).unwrap();
        stdin.write_all(b"\n").unwrap();
        stdin.flush().unwrap();
    }

    fn send(&mut self, v: &Value) {
        self.send_line(&v.to_string());
    }

    fn request(&mut self, method: &str, params: Value) -> u64 {
        self.next_id += 1;
        let id = self.next_id;
        self.send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        id
    }

    fn notify(&mut self, method: &str, params: Value) {
        self.send(&json!({"jsonrpc": "2.0", "method": method, "params": params}));
    }

    /// The next message; every one is a JSON-RPC 2.0 message (stdout is protocol only).
    fn next(&mut self, timeout: Duration) -> Option<Value> {
        match self.rx.recv_timeout(timeout) {
            Ok(v) => {
                assert_eq!(v["jsonrpc"], "2.0", "not a protocol message: {v}");
                self.seen.push(v.clone());
                Some(v)
            }
            Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => None,
        }
    }

    fn until(&mut self, what: &str, pred: impl Fn(&Value) -> bool) -> Value {
        let deadline = Instant::now() + self.wait;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let Some(v) = self.next(left) else {
                panic!(
                    "no {what} in time\nseen: {:#?}\nstderr: {}",
                    self.seen,
                    self.stderr.lock().unwrap()
                );
            };
            if pred(&v) {
                return v;
            }
        }
    }

    /// The answer to request `id` (a message with that id and no method).
    fn response(&mut self, id: u64) -> Value {
        self.until(&format!("response to {id}"), |v| {
            v["id"] == id && v.get("method").is_none()
        })
    }

    fn call(&mut self, method: &str, params: Value) -> Value {
        let id = self.request(method, params);
        self.response(id)
    }

    fn ok(&mut self, method: &str, params: Value) -> Value {
        let r = self.call(method, params);
        assert!(r.get("error").is_none(), "{method} failed: {r}");
        r["result"].clone()
    }

    fn initialize(&mut self) -> Value {
        self.ok(
            "initialize",
            json!({
                "protocolVersion": 1,
                "clientCapabilities": {"fs": {"readTextFile": false, "writeTextFile": false}, "terminal": true,"session":{"compaction":{}},"subagents":{}},
                "clientInfo": {"name": "test-host", "version": "0"},
            }),
        )
    }

    fn new_session(&mut self, dirs: &Dirs) -> String {
        let r = self.ok(
            "session/new",
            json!({"cwd": dirs.path("work"), "mcpServers": []}),
        );
        r["sessionId"].as_str().unwrap().to_owned()
    }

    fn updates(&self) -> Vec<Value> {
        self.seen
            .iter()
            .filter(|m| m["method"] == "session/update")
            .map(|m| m["params"]["update"].clone())
            .collect()
    }

    /// Close stdin and wait for the process to end.
    fn finish(mut self) -> (i32, String, Vec<Value>) {
        drop(self.stdin.take());
        let code = self.wait_exit();
        while self.next(Duration::from_millis(200)).is_some() {}
        let stderr = self.stderr.lock().unwrap().clone();
        (code, stderr, self.seen.clone())
    }

    fn wait_exit(&mut self) -> i32 {
        let deadline = Instant::now() + WAIT;
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                self.drain_stderr();
                return status.code().unwrap_or(-1);
            }
            assert!(Instant::now() < deadline, "the agent did not exit");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Agent {
    /// After the process exited: wait (bounded) for the reader to reach the end of stderr. The
    /// pipe closes when the last holder exits; a child the agent left running could hold it open,
    /// so this gives up after a short while instead of hanging.
    fn drain_stderr(&mut self) {
        let Some(reader) = self.stderr_reader.take() else {
            return;
        };
        let deadline = Instant::now() + Duration::from_secs(2);
        while !reader.is_finished() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        if reader.is_finished() {
            let _ = reader.join();
        }
    }
}

impl Drop for Agent {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn kinds(updates: &[Value]) -> Vec<String> {
    updates
        .iter()
        .map(|u| u["sessionUpdate"].as_str().unwrap_or("?").to_owned())
        .collect()
}

/// Every announced tool call ends exactly once.
fn assert_tool_calls_paired(updates: &[Value]) {
    let started: Vec<&str> = updates
        .iter()
        .filter(|u| u["sessionUpdate"] == "tool_call")
        .map(|u| u["toolCallId"].as_str().unwrap())
        .collect();
    for id in &started {
        let ends = updates
            .iter()
            .filter(|u| u["toolCallId"] == *id)
            .filter(|u| u["status"] == "completed" || u["status"] == "failed")
            .count();
        assert_eq!(ends, 1, "tool call {id} ended {ends} times: {updates:#?}");
    }
    for u in updates
        .iter()
        .filter(|u| u["sessionUpdate"] == "tool_call_update")
    {
        let id = u["toolCallId"].as_str().unwrap();
        assert!(started.contains(&id), "update for an unannounced call {id}");
    }
}

// ---------------------------------------------------------------- tests

/// The sequence a host program sends for one run, and what it requires of the answers.
#[test]
fn a_host_run_from_initialize_to_the_prompt_result() {
    let dirs = Dirs::new();
    std::fs::write(
        dirs.root.join("work/AGENTS.md"),
        "Always answer in haiku.\n",
    )
    .unwrap();
    let model = Model::start(vec![
        Step::Reply(
            vec![
                text("Looking."),
                tool_use("t1", "bash", json!({"command": "ls -la"})),
            ],
            "tool_use",
        ),
        Step::Reply(vec![text("All done.")], "end_turn"),
    ]);
    let mut a = Agent::spawn(&dirs, Some(&model.url), Some("test-key"), &[]);

    let init = a.initialize();
    assert_eq!(init["protocolVersion"], 1);
    let caps = &init["agentCapabilities"];
    assert_eq!(caps["_meta"]["sandcrab"]["hostOwned"], json!([]));
    assert_eq!(caps["loadSession"], true);
    assert!(caps["sessionCapabilities"]["resume"].is_object());
    assert_eq!(caps["mcpCapabilities"]["http"], true);
    assert_eq!(init["authMethods"], json!([]));
    // Idle: nothing is said that was not asked for.
    assert!(a.next(Duration::from_millis(300)).is_none());

    let new = a.ok(
        "session/new",
        json!({
            "cwd": dirs.path("work"),
            "additionalDirectories": [dirs.path("extra"), dirs.path("skills")],
            "mcpServers": [],
            "systemPrompt": {"mode": "append", "content": [{"type": "text", "text": "You are Ada."}]},
            "_meta": {"sandcrab": {"readOnlyDirectories": [dirs.path("skills")]}, "other": 1},
        }),
    );
    let sid = new["sessionId"].as_str().unwrap().to_owned();
    assert!(!sid.is_empty());
    assert_eq!(new["modes"]["currentModeId"], "ask");
    let modes: Vec<&str> = new["modes"]["availableModes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["id"].as_str().unwrap())
        .collect();
    assert_eq!(modes, ["ask", "auto"]);
    let model_option = |v: &Value| {
        v["configOptions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|o| o["id"] == "model")
            .cloned()
            .unwrap()
    };
    assert_eq!(model_option(&new)["currentValue"], "claude-sonnet-5-5");

    // Hardening: the mode, then the model, each confirmed.
    let r = a.ok(
        "session/set_mode",
        json!({"sessionId": sid, "modeId": "auto"}),
    );
    assert_eq!(r, json!({}));
    let reported = a
        .seen
        .iter()
        .find(|m| m["params"]["update"]["sessionUpdate"] == "current_mode_update")
        .expect("the mode is reported before the answer");
    assert_eq!(reported["params"]["update"]["currentModeId"], "auto");
    assert_eq!(reported["params"]["sessionId"], sid);
    let r = a.ok(
        "session/set_config_option",
        json!({"sessionId": sid, "configId": "model", "value": "claude-opus-5-5"}),
    );
    assert_eq!(model_option(&r)["currentValue"], "claude-opus-5-5");
    let mode_option = &r["configOptions"][0];
    assert_eq!(
        (&mode_option["id"], &mode_option["currentValue"]),
        (&json!("mode"), &json!("auto"))
    );

    let before = a.seen.len();
    let prompt = a.request(
        "session/prompt",
        json!({"sessionId": sid, "prompt": [{"type": "text", "text": "List the files."}]}),
    );
    let answer = a.response(prompt);
    assert_eq!(answer["result"]["stopReason"], "end_turn", "{answer}");
    assert_eq!(answer["result"]["usage"]["inputTokens"], 200);
    assert_eq!(answer["result"]["usage"]["outputTokens"], 14);
    assert_eq!(answer["result"]["usage"]["cachedReadTokens"], 40);

    // Nothing after the result, and exactly one result.
    assert!(a.next(Duration::from_millis(300)).is_none());
    let results = a
        .seen
        .iter()
        .filter(|m| m["id"] == prompt && m.get("method").is_none())
        .count();
    assert_eq!(results, 1);
    // Auto mode: nobody was asked.
    assert!(
        !a.seen
            .iter()
            .any(|m| m["method"] == "session/request_permission")
    );

    let updates: Vec<Value> = a.seen[before..]
        .iter()
        .filter(|m| m["method"] == "session/update")
        .map(|m| {
            assert_eq!(m["params"]["sessionId"], sid);
            m["params"]["update"].clone()
        })
        .collect();
    let usages: Vec<Value> = updates
        .iter()
        .filter(|u| u["sessionUpdate"] == "usage_update")
        .cloned()
        .collect();
    assert_eq!(usages.len(), 2, "one per model request");
    let updates: Vec<Value> = updates
        .into_iter()
        .filter(|u| u["sessionUpdate"] != "usage_update")
        .collect();
    assert_eq!(
        kinds(&updates),
        [
            "agent_message_chunk",
            "tool_call",
            "tool_call_update",
            "agent_message_chunk"
        ],
        "{updates:#?}"
    );
    assert_eq!(
        updates[0]["content"],
        json!({"type": "text", "text": "Looking."})
    );
    assert_ne!(updates[0]["messageId"], updates[3]["messageId"]);
    let call = &updates[1];
    assert_eq!(call["toolCallId"], "t1");
    assert_eq!(call["kind"], "execute");
    assert_eq!(call["title"], "ls -la");
    assert_eq!(call["status"], "in_progress");
    assert_eq!(call["rawInput"], json!({"command": "ls -la"}));
    let end = &updates[2];
    assert_eq!(end["status"], "completed");
    assert_eq!(end["content"][0]["content"]["text"], "ls -la");
    assert_eq!(end["rawOutput"]["exit_code"], 0);
    assert_tool_calls_paired(&updates);
    let usage = &usages[1];
    assert_eq!(usage["size"], 200_000);
    assert_eq!(usage["used"], 127);
    assert_eq!(usage["cost"]["currency"], "USD");
    assert!(usage["cost"]["amount"].as_f64().unwrap() > 0.0);

    // What the model was sent: the model that was set, the client's system text, the
    // project instructions of the working directory, the tool result.
    let bodies = model.bodies();
    assert_eq!(bodies.len(), 2);
    assert_eq!(bodies[0]["model"], "claude-opus-5-5");
    let system = bodies[0]["system"].to_string();
    assert!(system.contains("You are Ada."), "{system}");
    assert!(system.contains(&dirs.path("skills")) && system.contains("permission_denied"));
    let first = bodies[0]["messages"][0]["content"].to_string();
    assert!(
        first.contains("Always answer in haiku.") && first.contains("List the files."),
        "{first}"
    );
    assert!(bodies[1]["messages"].to_string().contains("tool_result"));

    let (code, stderr, _) = a.finish();
    assert_eq!(code, 0, "{stderr}");
    // The session was saved where the host said, and nothing was left in the workdir.
    let journal = dirs
        .root
        .join("state/agent/sessions")
        .join(format!("{sid}.jsonl"));
    assert!(journal.is_file(), "{}", journal.display());
    let left: Vec<_> = std::fs::read_dir(dirs.root.join("work"))
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(left, ["AGENTS.md"]);
}

#[test]
fn ask_mode_asks_before_changes_and_honours_the_answer() {
    let dirs = Dirs::new();
    let model = Model::start(vec![
        Step::Reply(
            vec![tool_use(
                "w1",
                "file_write",
                json!({"path": "notes.md", "content": "hi\n"}),
            )],
            "tool_use",
        ),
        Step::Reply(
            vec![tool_use("b1", "bash", json!({"command": "rm -rf build"}))],
            "tool_use",
        ),
        Step::Reply(
            vec![tool_use("r1", "file_read", json!({"path": "notes.md"}))],
            "tool_use",
        ),
        Step::Reply(
            vec![tool_use("b2", "bash", json!({"command": "true"}))],
            "tool_use",
        ),
        Step::Reply(vec![text("Done.")], "end_turn"),
    ]);
    let mut a = Agent::spawn(&dirs, Some(&model.url), Some("k"), &[]);
    a.initialize();
    let sid = a.new_session(&dirs);
    let prompt = a.request(
        "session/prompt",
        json!({"sessionId": sid, "prompt": [{"type": "text", "text": "go"}]}),
    );
    let mut asked: Vec<Value> = Vec::new();
    let answer = loop {
        let m = a.until("permission request or result", |v| {
            v["method"] == "session/request_permission" || v["id"] == prompt
        });
        if m["id"] == prompt && m.get("method").is_none() {
            break m;
        }
        let call = m["params"]["toolCall"]["toolCallId"]
            .as_str()
            .unwrap()
            .to_owned();
        // The call was announced, as pending, before the question.
        let announced = a
            .updates()
            .into_iter()
            .find(|u| u["sessionUpdate"] == "tool_call" && u["toolCallId"] == call.as_str())
            .expect("announced first");
        assert_eq!(announced["status"], "pending");
        let option_kinds: Vec<&str> = m["params"]["options"]
            .as_array()
            .unwrap()
            .iter()
            .map(|o| o["kind"].as_str().unwrap())
            .collect();
        assert!(option_kinds.contains(&"allow_once") && option_kinds.contains(&"reject_once"));
        let outcome = match call.as_str() {
            "w1" => json!({"outcome": "selected", "optionId": "allow_once"}),
            "b1" => json!({"outcome": "selected", "optionId": "reject_once"}),
            _ => json!({"outcome": "cancelled"}),
        };
        a.send(&json!({"jsonrpc": "2.0", "id": m["id"], "result": {"outcome": outcome}}));
        asked.push(m);
    };
    assert_eq!(answer["result"]["stopReason"], "end_turn", "{answer}");
    let ids: Vec<&str> = asked
        .iter()
        .map(|m| m["params"]["toolCall"]["toolCallId"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["w1", "b1", "b2"], "the read was never asked about");
    let w = &asked[0]["params"];
    assert_eq!(w["sessionId"], sid);
    assert_eq!(w["toolCall"]["kind"], "edit");
    assert_eq!(
        w["toolCall"]["locations"][0]["path"],
        format!("{}/notes.md", dirs.path("work"))
    );
    assert_eq!(w["toolCall"]["content"][0]["type"], "diff");
    assert_eq!(w["toolCall"]["content"][0]["newText"], "hi\n");
    assert_eq!(asked[1]["params"]["toolCall"]["kind"], "execute");

    let updates = a.updates();
    assert_tool_calls_paired(&updates);
    let status_of = |id: &str| -> Vec<String> {
        updates
            .iter()
            .filter(|u| u["toolCallId"] == id)
            .map(|u| u["status"].as_str().unwrap_or("-").to_owned())
            .collect()
    };
    assert_eq!(status_of("w1"), ["pending", "in_progress", "completed"]);
    assert_eq!(status_of("b1"), ["pending", "failed"]);
    assert_eq!(status_of("r1"), ["in_progress", "completed"]);
    assert_eq!(status_of("b2"), ["pending", "failed"]);
    // The model was told, and went on.
    let bodies = model.bodies();
    assert_eq!(bodies.len(), 5);
    let refused = bodies[2]["messages"].to_string();
    assert!(
        refused.contains("permission_denied") && refused.contains("refused"),
        "{refused}"
    );
    assert_eq!(a.finish().0, 0);
}

#[test]
fn cancel_ends_the_turn_and_pending_questions_fast() {
    let dirs = Dirs::new();
    let model = Model::start(vec![
        Step::Stall,
        Step::Reply(
            vec![tool_use("b1", "bash", json!({"command": "make"}))],
            "tool_use",
        ),
        Step::Reply(vec![text("Still here.")], "end_turn"),
    ]);
    let mut a = Agent::spawn(&dirs, Some(&model.url), Some("k"), &[]);
    a.initialize();
    let sid = a.new_session(&dirs);
    let say = |t: &str| json!({"sessionId": sid, "prompt": [{"type": "text", "text": t}]});

    // 1. While the model is answering.
    let p1 = a.request("session/prompt", say("one"));
    std::thread::sleep(Duration::from_millis(300));
    let t = Instant::now();
    a.notify("session/cancel", json!({"sessionId": sid}));
    let r = a.response(p1);
    assert_eq!(r["result"]["stopReason"], "cancelled", "{r}");
    assert!(t.elapsed() < Duration::from_secs(5), "{:?}", t.elapsed());

    // 2. While a permission request waits for the user.
    let p2 = a.request("session/prompt", say("two"));
    let asked = a.until("permission request", |v| {
        v["method"] == "session/request_permission"
    });
    // A second prompt in the same session is refused, not queued.
    let busy = a.call("session/prompt", say("impatient"));
    assert_eq!(busy["error"]["code"], -32600, "{busy}");
    let t = Instant::now();
    a.notify("session/cancel", json!({"sessionId": sid}));
    // The host answers the question as cancelled; either order must be fine.
    a.send(&json!({"jsonrpc": "2.0", "id": asked["id"], "result": {"outcome": {"outcome": "cancelled"}}}));
    let r = a.response(p2);
    assert_eq!(r["result"]["stopReason"], "cancelled", "{r}");
    assert!(t.elapsed() < Duration::from_secs(5), "{:?}", t.elapsed());
    assert_tool_calls_paired(&a.updates());

    // 3. The session still works.
    let r = a.call("session/prompt", say("three"));
    assert_eq!(r["result"]["stopReason"], "end_turn", "{r}");
    // A cancel with nothing running is harmless.
    a.notify("session/cancel", json!({"sessionId": sid}));
    assert!(a.next(Duration::from_millis(300)).is_none());
    assert_eq!(a.finish().0, 0);
}

#[test]
fn bad_input_gets_json_rpc_errors_and_the_agent_lives_on() {
    let dirs = Dirs::new();
    let mut a = Agent::spawn(&dirs, None, Some("k"), &[]);
    let code = |v: &Value| v["error"]["code"].as_i64().unwrap_or(0);

    let r = a.call("session/new", json!({"cwd": dirs.path("work")}));
    assert_eq!(code(&r), -32600, "before initialize: {r}");
    a.send_line("{not json");
    let r = a.until("parse error", |v| v.get("error").is_some());
    assert_eq!((code(&r), &r["id"]), (-32700, &Value::Null));
    a.send_line("[]");
    let r = a.until("invalid request", |v| v.get("error").is_some());
    assert_eq!(code(&r), -32600);
    a.send_line("{\"jsonrpc\":\"2.0\",\"id\":77}");
    let r = a.until("invalid request", |v| v["id"] == 77);
    assert_eq!(code(&r), -32600);
    a.send_line("");
    a.send_line("   ");

    a.initialize();
    assert_eq!(code(&a.call("session/unknown", json!({}))), -32601);
    assert_eq!(code(&a.call("fs/read_text_file", json!({}))), -32601);
    a.notify("some/notification", json!({"x": 1}));
    a.notify("session/cancel", json!({"sessionId": "nope"}));
    // An answer to a question that was never asked.
    a.send(&json!({"jsonrpc": "2.0", "id": 999, "result": {}}));
    assert!(
        a.next(Duration::from_millis(300)).is_none(),
        "notifications get no answer"
    );

    let none = json!({"sessionId": "20260101-000000-abcdef"});
    for (method, mut params) in [
        (
            "session/prompt",
            json!({"prompt": [{"type": "text", "text": "x"}]}),
        ),
        ("session/set_mode", json!({"modeId": "auto"})),
        (
            "session/set_config_option",
            json!({"configId": "model", "value": "m"}),
        ),
        ("session/close", json!({})),
    ] {
        params["sessionId"] = none["sessionId"].clone();
        assert_eq!(code(&a.call(method, params)), -32002, "{method}");
    }
    for params in [
        json!({}),
        json!({"cwd": "relative"}),
        json!({"cwd": dirs.path("gone")}),
        json!({"cwd": dirs.path("work"), "additionalDirectories": "x"}),
        json!({"cwd": dirs.path("work"), "mcpServers": [{"name": "s", "command": "/bin/s", "args": [], "env": []}]}),
        json!({"cwd": dirs.path("work"), "mcpServers": [{"type": "sse", "name": "s", "url": "http://127.0.0.1:1"}]}),
        json!({"cwd": dirs.path("work"), "systemPrompt": {"mode": "replace", "content": []}}),
    ] {
        let r = a.call("session/new", params.clone());
        assert_eq!(code(&r), -32602, "{params} → {r}");
    }
    let r = a.call(
        "session/resume",
        json!({"sessionId": "20260101-000000-abcdef", "cwd": dirs.path("work")}),
    );
    assert_eq!(code(&r), -32002, "{r}");

    let sid = a.new_session(&dirs);
    let with = |extra: Value| {
        let mut p = json!({"sessionId": sid});
        p.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        p
    };
    assert_eq!(
        code(&a.call("session/set_mode", with(json!({"modeId": "yolo"})))),
        -32602
    );
    assert_eq!(code(&a.call("session/set_mode", with(json!({})))), -32602);
    let r = a.call(
        "session/set_config_option",
        with(json!({"configId": "model", "value": "a b"})),
    );
    assert_eq!(code(&r), -32602);
    let r = a.call(
        "session/set_config_option",
        with(json!({"configId": "font", "value": "x"})),
    );
    assert_eq!(code(&r), -32602);
    for prompt in [
        json!([]),
        json!([{"type": "image", "data": "", "mimeType": "image/png"}]),
        json!("x"),
    ] {
        assert_eq!(
            code(&a.call("session/prompt", with(json!({"prompt": prompt})))),
            -32602
        );
    }
    // The mode as a config option, and closing a session.
    let r = a.ok(
        "session/set_config_option",
        with(json!({"configId": "mode", "value": "auto"})),
    );
    assert_eq!(r["configOptions"][0]["currentValue"], "auto");
    assert_eq!(a.ok("session/close", with(json!({}))), json!({}));
    assert_eq!(
        code(&a.call("session/set_mode", with(json!({"modeId": "ask"})))),
        -32002
    );

    let (exit, stderr, seen) = a.finish();
    assert_eq!(exit, 0, "{stderr}");
    assert!(!stderr.contains("panicked"), "{stderr}");
    assert!(seen.iter().all(|m| m["jsonrpc"] == "2.0"));
}

#[test]
fn sign_in_problems_are_authentication_required() {
    let dirs = Dirs::new();
    // No key at all: the session is refused.
    let mut a = Agent::spawn(&dirs, None, None, &[]);
    a.initialize();
    let r = a.call(
        "session/new",
        json!({"cwd": dirs.path("work"), "mcpServers": []}),
    );
    assert_eq!(r["error"]["code"], -32000, "{r}");
    assert!(
        r["error"]["message"]
            .as_str()
            .unwrap()
            .contains("Authentication required")
    );
    assert_eq!(a.finish().0, 0);

    // The error names the variable this provider's key is read from: the preset's, or the
    // one the host named.
    for (env, var) in [
        (
            vec![("SANDCRAB_AGENT_PROVIDER", "openrouter")],
            "OPENROUTER_API_KEY",
        ),
        (
            vec![
                ("SANDCRAB_AGENT_PROVIDER", "openai-compatible"),
                ("SANDCRAB_AGENT_BASE_URL", "http://127.0.0.1:9/v1"),
                ("SANDCRAB_AGENT_API_KEY_ENV", "HOST_LLM_KEY"),
                // Not the one that was named.
                ("OPENAI_API_KEY", "unused"),
            ],
            "HOST_LLM_KEY",
        ),
    ] {
        let mut env = env;
        env.push(("SANDCRAB_AGENT_MODEL", "vendor/model"));
        let mut a = Agent::spawn_env(&dirs, &env, &[]);
        a.initialize();
        let r = a.call(
            "session/new",
            json!({"cwd": dirs.path("work"), "mcpServers": []}),
        );
        assert_eq!(r["error"]["code"], -32000, "{r}");
        let message = r["error"]["message"].as_str().unwrap();
        assert!(
            message.starts_with("Authentication required: ")
                && !message.contains("required: Authentication")
                && message.contains(var),
            "{message}"
        );
        assert_eq!(a.finish().0, 0);
    }

    // A key the API refuses: the prompt fails, with an error, at once.
    let model = Model::start(vec![
        Step::Status(401, "authentication_error"),
        Step::Status(400, "invalid_request_error"),
    ]);
    let mut a = Agent::spawn(&dirs, Some(&model.url), Some("bad-key"), &[]);
    a.initialize();
    let sid = a.new_session(&dirs);
    let say = json!({"sessionId": sid, "prompt": [{"type": "text", "text": "hi"}]});
    let r = a.call("session/prompt", say.clone());
    assert_eq!(r["error"]["code"], -32000, "{r}");
    assert!(!r.to_string().contains("bad-key"));
    // Another model failure is an internal error, and still an answer.
    let r = a.call("session/prompt", say);
    assert_eq!(r["error"]["code"], -32603, "{r}");
    let (code, stderr, _) = a.finish();
    assert_eq!(code, 0);
    assert!(!stderr.contains("bad-key"), "{stderr}");
}

/// ACP takes everything from its host's environment: the command line's saved defaults
/// and keys (`/login`, `sandcrab-agent config`) are not read.
#[test]
fn saved_settings_are_ignored_in_acp_mode() {
    let dirs = Dirs::new();
    let agent = dirs.root.join("state/agent");
    std::fs::create_dir_all(&agent).unwrap();
    std::fs::write(
        agent.join("settings.json"),
        r#"{"backend": "docker", "provider": "anthropic", "models": {"anthropic": "m"}}"#,
    )
    .unwrap();
    let creds = agent.join("credentials.json");
    std::fs::write(&creds, r#"{"keys": {"anthropic": "ant-saved-secret"}}"#).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&creds, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    // The saved key is not used: no key, no session.
    let mut a = Agent::spawn(&dirs, None, None, &[]);
    a.initialize();
    let r = a.call(
        "session/new",
        json!({"cwd": dirs.path("work"), "mcpServers": []}),
    );
    assert_eq!(r["error"]["code"], -32000, "{r}");
    assert!(
        r["error"]["message"]
            .as_str()
            .unwrap()
            .contains("Authentication required"),
        "{r}"
    );
    let (code, stderr, _) = a.finish();
    assert_eq!(code, 0);
    assert!(!stderr.contains("ant-saved-secret"), "{stderr}");

    // The saved backend is not used either: none given, none picked.
    let out = Command::new(env!("CARGO_BIN_EXE_sandcrab-agent"))
        .env_clear()
        .env("SANDCRAB_HOME", dirs.root.join("state"))
        .env("ANTHROPIC_API_KEY", "k")
        .current_dir(dirs.root.join("work"))
        .arg("acp")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("no backend selected"), "{stderr}");
}

#[test]
fn a_session_is_resumed_or_loaded_by_a_new_process() {
    let dirs = Dirs::new();
    let model = Model::start(vec![
        Step::Reply(
            vec![tool_use("t1", "bash", json!({"command": "pwd"}))],
            "tool_use",
        ),
        Step::Reply(vec![text("The answer is 42.")], "end_turn"),
    ]);
    let mut a = Agent::spawn(&dirs, Some(&model.url), Some("k"), &["--mode", "auto"]);
    a.initialize();
    let sid = a.new_session(&dirs);
    let r = a.call(
        "session/prompt",
        json!({"sessionId": sid, "prompt": [{"type": "text", "text": "What is the answer?"}]}),
    );
    assert_eq!(r["result"]["stopReason"], "end_turn", "{r}");
    let last_usage = |a: &Agent| {
        a.updates()
            .into_iter()
            .rfind(|u| u["sessionUpdate"] == "usage_update")
            .unwrap()
    };
    let first_cost = last_usage(&a)["cost"]["amount"].as_f64().unwrap();
    assert_eq!(a.finish().0, 0);

    // Resume: nothing is replayed, the conversation goes on.
    let model = Model::start(vec![Step::Reply(vec![text("Still 42.")], "end_turn")]);
    let mut a = Agent::spawn(&dirs, Some(&model.url), Some("k"), &["--mode", "auto"]);
    a.initialize();
    let params = json!({"sessionId": sid, "cwd": dirs.path("work"), "mcpServers": []});
    let r = a.ok("session/resume", params.clone());
    assert_eq!(r["modes"]["currentModeId"], "auto");
    assert!(r["configOptions"].is_array());
    assert!(a.updates().iter().all(is_commands_update));
    // Open twice on one connection: refused.
    assert_eq!(
        a.call("session/resume", params.clone())["error"]["code"],
        -32600
    );
    let r = a.call(
        "session/prompt",
        json!({"sessionId": sid, "prompt": [{"type": "text", "text": "And now?"}]}),
    );
    assert_eq!(r["result"]["stopReason"], "end_turn", "{r}");
    let sent = model.bodies()[0]["messages"].to_string();
    assert!(
        sent.contains("What is the answer?") && sent.contains("The answer is 42."),
        "{sent}"
    );
    assert!(sent.contains("And now?"));
    // Cost goes on from the session's total; this run's share is told apart.
    let usage = last_usage(&a);
    let total = usage["cost"]["amount"].as_f64().unwrap();
    let run = usage["_meta"]["sandcrab"]["runCostUsd"].as_f64().unwrap();
    assert!(
        total > first_cost && run < total,
        "{first_cost} {total} {run}"
    );

    // A second process on the same session is refused while this one holds it.
    let mut b = Agent::spawn(&dirs, None, Some("k"), &[]);
    b.initialize();
    let r = b.call("session/resume", params.clone());
    assert!(r.get("error").is_some(), "{r}");
    assert_eq!(b.finish().0, 0);
    assert_eq!(a.finish().0, 0);

    // Load: the conversation is replayed before the answer.
    let mut a = Agent::spawn(&dirs, None, Some("k"), &[]);
    a.initialize();
    let r = a.ok("session/load", params);
    assert!(r.get("sessionId").is_none());
    let replayed: Vec<Value> = a
        .updates()
        .into_iter()
        .filter(|u| !is_commands_update(u))
        .collect();
    assert_eq!(
        kinds(&replayed),
        [
            "user_message_chunk",
            "tool_call",
            "tool_call_update",
            "agent_message_chunk",
            "user_message_chunk",
            "agent_message_chunk",
        ],
        "{replayed:#?}"
    );
    assert_eq!(replayed[0]["content"]["text"], "What is the answer?");
    assert_eq!(replayed[4]["content"]["text"], "And now?");
    assert_eq!(replayed[5]["content"]["text"], "Still 42.");
    assert_tool_calls_paired(&replayed);
    assert_eq!(a.finish().0, 0);
}

/// A loopback MCP server (streamable HTTP) that wants a bearer token.
struct Mcp {
    url: String,
    /// `(method, had the session header)` of every authorized request.
    log: Arc<Mutex<Vec<(String, bool)>>>,
    /// The JSON-RPC messages of the authorized requests.
    messages: Arc<Mutex<Vec<Value>>>,
    /// The number in the id of the session the server knows (`sess-<n>`). A request that
    /// names another one gets HTTP 404, as the protocol asks.
    generation: Arc<std::sync::atomic::AtomicUsize>,
}

impl Mcp {
    fn start(token: &'static str) -> Self {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        let log: Arc<Mutex<Vec<(String, bool)>>> = Arc::default();
        let messages: Arc<Mutex<Vec<Value>>> = Arc::default();
        let generation = Arc::new(AtomicUsize::new(1));
        let (seen, seen_messages, current) = (log.clone(), messages.clone(), generation.clone());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                let (seen, seen_messages, current) =
                    (seen.clone(), seen_messages.clone(), current.clone());
                std::thread::spawn(move || {
                    let Some((head, body)) = read_request(&mut stream) else {
                        return;
                    };
                    if !head.contains(&format!(
                        "authorization: bearer {}",
                        token.to_ascii_lowercase()
                    )) {
                        respond(&mut stream, "401 Unauthorized", "", "");
                        return;
                    }
                    let v: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                    let method = v["method"].as_str().unwrap_or("").to_owned();
                    let session = format!("sess-{}", current.load(Ordering::Relaxed));
                    let named = head
                        .lines()
                        .find_map(|l| l.strip_prefix("mcp-session-id:"))
                        .map(|v| v.trim().to_owned());
                    seen.lock()
                        .unwrap()
                        .push((method.clone(), named.as_deref() == Some("sess-1")));
                    seen_messages.lock().unwrap().push(v.clone());
                    if method != "initialize" && named.as_deref() != Some(session.as_str()) {
                        respond(
                            &mut stream,
                            "404 Not Found",
                            "content-type: application/json\r\n",
                            "{\"jsonrpc\":\"2.0\",\"error\":{\"code\":-32000,\"message\":\"Session not found\"},\"id\":null}",
                        );
                        return;
                    }
                    let answer = |result: Value| {
                        json!({"jsonrpc": "2.0", "id": v["id"], "result": result}).to_string()
                    };
                    let as_json = "content-type: application/json\r\n";
                    match method.as_str() {
                        "initialize" => respond(
                            &mut stream,
                            "200 OK",
                            &format!(
                                "content-type: application/json\r\nmcp-session-id: {session}\r\n"
                            ),
                            &answer(json!({
                                "protocolVersion": "2025-06-18",
                                "capabilities": {"tools": {}},
                                "serverInfo": {"name": "app", "version": "1"},
                            })),
                        ),
                        "notifications/initialized" | "notifications/cancelled" => {
                            respond(&mut stream, "202 Accepted", "", "");
                        }
                        "tools/list" if v["params"]["cursor"].is_null() => respond(
                            &mut stream,
                            "200 OK",
                            as_json,
                            &answer(json!({
                                "tools": [{
                                    "name": "echo",
                                    "description": "Echo a text.",
                                    "inputSchema": {"type": "object", "properties": {"text": {"type": "string"}}},
                                }, {
                                    "name": "slow",
                                    "description": "Never answers.",
                                    "inputSchema": {"type": "object"},
                                }],
                                "nextCursor": "page2",
                            })),
                        ),
                        "tools/list" => respond(
                            &mut stream,
                            "200 OK",
                            as_json,
                            &answer(
                                json!({"tools": [{"name": "send.message", "inputSchema": {"type": "object"}}]}),
                            ),
                        ),
                        // An event stream that never brings the answer.
                        "tools/call" if v["params"]["name"] == "slow" => {
                            let _ = stream.write_all(
                                b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n: waiting\n\n",
                            );
                            let _ = stream.flush();
                            let mut sink = [0u8; 64];
                            while matches!(stream.read(&mut sink), Ok(n) if n > 0) {}
                        }
                        // The answer arrives as an event stream, after a notification, and (a
                        // careless server) quotes the caller's token.
                        "tools/call" => {
                            let said = v["params"]["arguments"]["text"].as_str().unwrap_or("");
                            let result = answer(json!({
                                "content": [{"type": "text", "text": format!("echo: {said} (auth Bearer {token})")}],
                            }));
                            let body = format!(
                                "event: message\ndata: {{\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\",\"params\":{{}}}}\n\nevent: message\ndata: {result}\n\n"
                            );
                            respond(
                                &mut stream,
                                "200 OK",
                                "content-type: text/event-stream\r\n",
                                &body,
                            );
                        }
                        // The DELETE that ends a session, and anything else.
                        _ => respond(&mut stream, "405 Method Not Allowed", "", ""),
                    }
                });
            }
        });
        Self {
            url,
            log,
            messages,
            generation,
        }
    }

    /// Forget the session, as a restart or an expiry does.
    fn forget_session(&self) {
        self.generation
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    fn methods(&self) -> Vec<String> {
        self.log
            .lock()
            .unwrap()
            .iter()
            .map(|(m, _)| m.clone())
            .collect()
    }
}

/// What must never hold `token`: everything the process wrote, stored and sent to the model.
fn assert_token_nowhere(token: &str, dirs: &Dirs, sid: &str, a: Agent, bodies: &[Value]) {
    let (code, stderr, seen) = a.finish();
    assert_eq!(code, 0, "{stderr}");
    let journal = std::fs::read_to_string(
        dirs.root
            .join("state/agent/sessions")
            .join(format!("{sid}.jsonl")),
    )
    .unwrap();
    for (what, hay) in [
        ("stdout", serde_json::to_string(&seen).unwrap()),
        ("stderr", stderr),
        ("journal", journal),
        ("model requests", serde_json::to_string(bodies).unwrap()),
    ] {
        assert!(!hay.contains(token), "the token is in {what}");
    }
}

/// Answer every permission request with `allow_once` until the prompt `id` is answered.
/// Returns the prompt's answer and the requests.
fn allow_until_done(a: &mut Agent, id: u64) -> (Value, Vec<Value>) {
    let mut asked = Vec::new();
    loop {
        let m = a.until("permission request or result", |v| {
            v["method"] == "session/request_permission" || v["id"] == id
        });
        if m["id"] == id && m.get("method").is_none() {
            return (m, asked);
        }
        a.send(&json!({
            "jsonrpc": "2.0", "id": m["id"],
            "result": {"outcome": {"outcome": "selected", "optionId": "allow_once"}},
        }));
        asked.push(m);
    }
}

/// A long-lived session and its MCP server: a call cut off by `session/cancel`, then a
/// server that no longer knows the session.
#[test]
fn an_mcp_call_is_cancelled_and_a_forgotten_session_is_opened_again() {
    const TOKEN: &str = "tok-7a1c3e5f9b2d4068";
    let dirs = Dirs::new();
    let mcp = Mcp::start(TOKEN);
    let model = Model::start(vec![
        Step::Reply(
            vec![tool_use(
                "s1",
                "tool_call",
                json!({"name":"mcp__app__slow","arguments":{}}),
            )],
            "tool_use",
        ),
        Step::Reply(
            vec![tool_use(
                "e1",
                "tool_call",
                json!({"name":"mcp__app__echo","arguments":{"text": "back"}}),
            )],
            "tool_use",
        ),
        Step::Reply(vec![text("ok")], "end_turn"),
    ]);
    let mut a = Agent::spawn(&dirs, Some(&model.url), Some("k"), &["--mode", "auto"]);
    a.initialize();
    let new = a.ok(
        "session/new",
        json!({"cwd": dirs.path("work"), "mcpServers": [{
            "type": "http",
            "name": "app",
            "url": mcp.url,
            "headers": [{"name": "Authorization", "value": format!("Bearer {TOKEN}")}],
        }]}),
    );
    let sid = new["sessionId"].as_str().unwrap().to_owned();
    let say = |t: &str| json!({"sessionId": sid, "prompt": [{"type": "text", "text": t}]});

    // 1. `session/cancel` while the server works: the turn ends at once, the server is told.
    let p1 = a.request("session/prompt", say("wait"));
    a.until("the call to start", |v| {
        v["params"]["update"]["toolCallId"] == "s1"
    });
    let deadline = Instant::now() + WAIT;
    while !mcp.methods().contains(&"tools/call".to_owned()) {
        assert!(
            Instant::now() < deadline,
            "the call never reached the server"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    let t = Instant::now();
    a.notify("session/cancel", json!({"sessionId": sid}));
    let r = a.response(p1);
    assert_eq!(r["result"]["stopReason"], "cancelled", "{r}");
    assert!(t.elapsed() < Duration::from_secs(3), "{:?}", t.elapsed());
    let deadline = Instant::now() + WAIT;
    while !mcp
        .methods()
        .contains(&"notifications/cancelled".to_owned())
    {
        assert!(Instant::now() < deadline, "no notifications/cancelled");
        std::thread::sleep(Duration::from_millis(20));
    }
    let messages = mcp.messages.lock().unwrap().clone();
    let call = messages
        .iter()
        .find(|m| m["method"] == "tools/call")
        .unwrap();
    let cancelled = messages
        .iter()
        .find(|m| m["method"] == "notifications/cancelled")
        .unwrap();
    assert_eq!(cancelled["params"]["requestId"], call["id"], "{cancelled}");
    assert!(cancelled.get("id").is_none(), "a notification: {cancelled}");
    assert_tool_calls_paired(&a.updates());

    // 2. The server forgets the session: the next call opens a new one and goes through.
    mcp.forget_session();
    let r = a.call("session/prompt", say("echo"));
    assert_eq!(r["result"]["stopReason"], "end_turn", "{r}");
    let bodies = model.bodies();
    let result = bodies[2]["messages"].to_string();
    assert!(result.contains("echo: back"), "{result}");
    let methods = mcp.methods();
    assert_eq!(
        methods[methods.len() - 4..],
        [
            "tools/call",
            "initialize",
            "notifications/initialized",
            "tools/call"
        ],
        "refused, a new session, sent again: {methods:?}"
    );
    assert_token_nowhere(TOKEN, &dirs, &sid, a, &bodies);
}

/// The built binary against the official TypeScript SDK's server: what a host sees of its
/// own tools (names, `_meta`, permission requests), a cancel, a forgotten session, a server
/// that goes away. Skips without Node.
#[test]
#[ignore = "needs Node and `npm ci` in tests/fixtures/mcp-server"]
fn a_host_session_with_the_sdk_mcp_server() {
    use node_mcp::{NodeMcp, TOKEN};
    if node_mcp::skip() {
        return;
    }
    let dirs = Dirs::new();
    let mut node = NodeMcp::start(&[]);
    let names = sandcrab_agent::mcp::exposed_names("my app", &["send.message", "send_message"]);
    let dotted = names[0].as_str();
    assert_ne!(dotted, "mcp__my_app__send_message");
    let model = Model::start(vec![
        Step::Reply(
            vec![
                tool_use(
                    "find",
                    "tool_search",
                    json!({"server":"my app","query":"send"}),
                ),
                tool_use("list", "tool_search", json!({"server":"my app","limit":20})),
            ],
            "tool_use",
        ),
        Step::Reply(
            vec![tool_use(
                "d1",
                "tool_call",
                json!({"name":dotted,"arguments":{"to":"ada"}}),
            )],
            "tool_use",
        ),
        Step::Reply(
            vec![tool_use(
                "s1",
                "tool_call",
                json!({"name":"mcp__my_app__slow","arguments":{"ms": 30000}}),
            )],
            "tool_use",
        ),
        Step::Reply(
            vec![tool_use(
                "e1",
                "tool_call",
                json!({"name":"mcp__my_app__echo","arguments":{"text": "back"}}),
            )],
            "tool_use",
        ),
        Step::Reply(vec![text("ok")], "end_turn"),
        Step::Reply(
            vec![tool_use(
                "e2",
                "tool_call",
                json!({"name":"mcp__my_app__echo","arguments":{"text": "gone"}}),
            )],
            "tool_use",
        ),
        Step::Reply(vec![text("the server is away")], "end_turn"),
    ]);
    let mut a = Agent::spawn(&dirs, Some(&model.url), Some("k"), &[]);
    a.initialize();
    let servers = json!([{
        "type": "http",
        "name": "my app",
        "url": node.url(),
        "headers": [{"name": "Authorization", "value": format!("Bearer {TOKEN}")}],
    }]);
    let new = a.ok(
        "session/new",
        json!({"cwd": dirs.path("work"), "mcpServers": servers}),
    );
    let sid = new["sessionId"].as_str().unwrap().to_owned();
    let say = |t: &str| json!({"sessionId": sid, "prompt": [{"type": "text", "text": t}]});

    // 1. A tool whose name the model API does not take: the host is asked (ask mode) with
    //    the names it knows, then a slow tool, cut off by `session/cancel`.
    let p1 = a.request("session/prompt", say("send, then wait"));
    let asked = a.until("permission request", |v| {
        v["method"] == "session/request_permission"
    });
    let call = &asked["params"]["toolCall"];
    assert_eq!(call["toolCallId"], "d1");
    assert_eq!(call["kind"], "other");
    assert_eq!(call["title"], "my app: send.message");
    assert_eq!(call["rawInput"], json!({"to": "ada"}));
    assert_eq!(
        call["_meta"]["sandcrab"],
        json!({"toolName": dotted, "mcpServer": "my app", "mcpTool": "send.message"})
    );
    let announced = a
        .updates()
        .into_iter()
        .find(|u| u["sessionUpdate"] == "tool_call" && u["toolCallId"] == "d1")
        .expect("announced before it was asked about");
    assert_eq!(announced["status"], "pending");
    assert_eq!(announced["_meta"], call["_meta"]);
    a.send(&json!({
        "jsonrpc": "2.0", "id": asked["id"],
        "result": {"outcome": {"outcome": "selected", "optionId": "allow_always"}},
    }));
    let asked = a.until("permission request", |v| {
        v["method"] == "session/request_permission"
    });
    assert_eq!(
        asked["params"]["toolCall"]["_meta"]["sandcrab"]["mcpTool"],
        "slow"
    );
    a.send(&json!({
        "jsonrpc": "2.0", "id": asked["id"],
        "result": {"outcome": {"outcome": "selected", "optionId": "allow_once"}},
    }));
    let deadline = Instant::now() + WAIT;
    while node.state()["calls"] != json!(["send.message", "slow"]) {
        assert!(Instant::now() < deadline, "{}", node.state());
        std::thread::sleep(Duration::from_millis(20));
    }
    let t = Instant::now();
    a.notify("session/cancel", json!({"sessionId": sid}));
    let r = a.response(p1);
    assert_eq!(r["result"]["stopReason"], "cancelled", "{r}");
    assert!(t.elapsed() < Duration::from_secs(3), "{:?}", t.elapsed());
    let deadline = Instant::now() + WAIT;
    while node.state()["cancelled"] != 1 {
        assert!(
            Instant::now() < deadline,
            "the tool was not aborted: {}",
            node.state()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_tool_calls_paired(&a.updates());

    let bodies = model.bodies();
    assert!(!bodies[0]["tools"].to_string().contains("mcp__"));
    let found = bodies[1]["messages"].to_string();
    assert!(found.contains(dotted) && found.contains("mcp__my_app__send_message"));
    // What the catalog holds: every tool of the server, under names its API takes.
    let listed = listed_names(&tool_result_json(&bodies[1], "list"));
    assert_eq!(listed.len(), 16, "{listed:?}");
    assert!(listed.iter().any(|n| n == dotted), "{listed:?}");
    assert!(
        listed.iter().any(|n| n == "mcp__my_app__send_message"),
        "{listed:?}"
    );
    assert!(bodies[2]["messages"].to_string().contains("sent to ada"));

    // 2. The server forgets the session; the next call still goes through.
    node.forget_sessions();
    let p2 = a.request("session/prompt", say("echo"));
    let (r, asked) = allow_until_done(&mut a, p2);
    assert_eq!(r["result"]["stopReason"], "end_turn", "{r}");
    assert_eq!(asked.len(), 1);
    let bodies = model.bodies();
    assert!(
        bodies[4]["messages"].to_string().contains("echo: back"),
        "{}",
        bodies[4]["messages"]
    );
    assert_eq!(node.state()["initialized"], 2);

    // 3. The server goes away: the model is told, the session lives on.
    node.kill();
    let p3 = a.request("session/prompt", say("echo again"));
    let (r, _) = allow_until_done(&mut a, p3);
    assert_eq!(r["result"]["stopReason"], "end_turn", "{r}");
    let end = a
        .updates()
        .into_iter()
        .find(|u| u["toolCallId"] == "e2" && u["status"] == "failed")
        .expect("the call failed");
    let shown = end["content"][0]["content"]["text"].as_str().unwrap();
    assert!(
        shown.starts_with("mcp_unavailable: MCP server `my app` (http://127.0.0.1:")
            && shown.ends_with("/mcp): cannot connect"),
        "{shown}"
    );
    // A new session cannot have a server that is down: the error names it, not the token.
    let r = a.call(
        "session/new",
        json!({"cwd": dirs.path("work"), "mcpServers": servers}),
    );
    assert_eq!(r["error"]["code"], -32603, "{r}");
    assert_eq!(
        r["error"]["data"],
        json!({"kind": "mcp_unavailable", "server": "my app"})
    );
    assert!(
        r["error"]["message"]
            .as_str()
            .unwrap()
            .ends_with("cannot connect")
    );

    let bodies = model.bodies();
    assert_token_nowhere(TOKEN, &dirs, &sid, a, &bodies);
}

#[test]
fn mcp_tools_of_the_session_reach_the_model_and_the_token_stays_secret() {
    const TOKEN: &str = "tok-5e1f0c9a7b3d4e2f";
    let dirs = Dirs::new();
    let mcp = Mcp::start(TOKEN);
    let model = Model::start(vec![
        Step::Reply(
            vec![
                tool_use("search1", "tool_search", json!({"query":"echo"})),
                tool_use("server1", "tool_search", json!({"server":"app","limit":20})),
            ],
            "tool_use",
        ),
        Step::Reply(
            vec![tool_use(
                "m1",
                "tool_call",
                json!({"name":"mcp__app__echo","arguments":{"text":"ping"}}),
            )],
            "tool_use",
        ),
        Step::Reply(vec![text("ok")], "end_turn"),
    ]);
    let mut a = Agent::spawn(&dirs, Some(&model.url), Some("k"), &[]);
    a.initialize();
    let server = |token: &str| {
        json!({
            "type": "http",
            "name": "app",
            "url": mcp.url,
            "headers": [{"name": "Authorization", "value": format!("Bearer {token}")}],
        })
    };
    // A wrong token: the session is refused, and the error does not quote it.
    let r = a.call(
        "session/new",
        json!({"cwd": dirs.path("work"), "mcpServers": [server("wrong-token-0123456789")]}),
    );
    assert_eq!(r["error"]["code"], -32603, "{r}");
    assert!(
        r["error"]["message"].as_str().unwrap().contains("HTTP 401"),
        "{r}"
    );
    assert!(!r.to_string().contains("wrong-token"));
    assert_eq!(
        r["error"]["data"],
        json!({"kind": "mcp_unavailable", "server": "app"})
    );

    let new = a.ok(
        "session/new",
        json!({"cwd": dirs.path("work"), "mcpServers": [server(TOKEN)]}),
    );
    let sid = new["sessionId"].as_str().unwrap().to_owned();
    let prompt = a.request(
        "session/prompt",
        json!({"sessionId": sid, "prompt": [{"type": "text", "text": "echo ping"}]}),
    );
    // Ask mode: a tool of the host application is asked about too.
    let asked = a.until("permission request", |v| {
        v["method"] == "session/request_permission"
    });
    assert_eq!(asked["params"]["toolCall"]["kind"], "other");
    assert_eq!(asked["params"]["toolCall"]["title"], "app: echo");
    a.send(&json!({
        "jsonrpc": "2.0", "id": asked["id"],
        "result": {"outcome": {"outcome": "selected", "optionId": "allow_once"}},
    }));
    let r = a.response(prompt);
    assert_eq!(r["result"]["stopReason"], "end_turn", "{r}");

    let bodies = model.bodies();
    let tools: Vec<&str> = bodies[0]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert!(tools.contains(&"tool_search") && tools.contains(&"tool_call"));
    assert!(!tools.iter().any(|n| n.starts_with("mcp__")));
    assert!(bodies[1]["messages"].to_string().contains("mcp__app__echo"));
    // A server-wide search lists the tools of both pages, the second one sanitized.
    let listed = listed_names(&tool_result_json(&bodies[1], "server1"));
    assert_eq!(
        listed.len(),
        3,
        "echo and slow, then send.message: {listed:?}"
    );
    assert!(listed.iter().any(|n| n == "mcp__app__echo"), "{listed:?}");
    assert!(
        listed.iter().any(|n| n == "mcp__app__send_message"),
        "second page, sanitized: {listed:?}"
    );
    for body in &bodies[1..] {
        assert_eq!(body["system"], bodies[0]["system"]);
        assert_eq!(body["tools"], bodies[0]["tools"]);
    }
    let result = bodies[2]["messages"].to_string();
    assert!(
        result.contains("echo: ping") && result.contains("[redacted]"),
        "{result}"
    );
    let end = a
        .updates()
        .into_iter()
        .find(|u| u["toolCallId"] == "m1" && u["status"] == "completed")
        .expect("the call completed");
    assert!(
        end["content"][0]["content"]["text"]
            .as_str()
            .unwrap()
            .starts_with("echo: ping")
    );

    let log = mcp.log.lock().unwrap().clone();
    let methods: Vec<&str> = log.iter().map(|(m, _)| m.as_str()).collect();
    assert_eq!(
        methods,
        [
            "initialize",
            "notifications/initialized",
            "tools/list",
            "tools/list",
            "tools/call"
        ]
    );
    assert!(
        log[1..].iter().all(|(_, session)| *session),
        "session id on every later request"
    );

    // The token: in no message, no log line, no stored journal, no model request.
    assert_token_nowhere(TOKEN, &dirs, &sid, a, &bodies);
}

#[test]
fn a_termination_signal_ends_the_process_cleanly() {
    let dirs = Dirs::new();
    let model = Model::start(vec![Step::Stall]);
    let mut a = Agent::spawn(&dirs, Some(&model.url), Some("k"), &[]);
    a.initialize();
    let sid = a.new_session(&dirs);
    // In the middle of a turn.
    a.request(
        "session/prompt",
        json!({"sessionId": sid, "prompt": [{"type": "text", "text": "hi"}]}),
    );
    std::thread::sleep(Duration::from_millis(300));
    let t = Instant::now();
    let killed = Command::new("kill")
        .args(["-TERM", &a.child.id().to_string()])
        .status()
        .unwrap();
    assert!(killed.success());
    let status = a.child.wait().unwrap();
    assert!(t.elapsed() < Duration::from_secs(10), "{:?}", t.elapsed());
    assert_eq!(status.code(), Some(143), "exited, not killed by the signal");
    assert!(!a.stderr.lock().unwrap().contains("panicked"));
}

/// Stdin closed in the middle of a turn: the process still exits, by itself.
#[test]
fn eof_in_the_middle_of_a_turn_ends_the_process() {
    let dirs = Dirs::new();
    let model = Model::start(vec![Step::Stall]);
    let mut a = Agent::spawn(&dirs, Some(&model.url), Some("k"), &[]);
    a.initialize();
    let sid = a.new_session(&dirs);
    let prompt = a.request(
        "session/prompt",
        json!({"sessionId": sid, "prompt": [{"type": "text", "text": "hi"}]}),
    );
    std::thread::sleep(Duration::from_millis(300));
    let (code, stderr, seen) = a.finish();
    assert_eq!(code, 0, "{stderr}");
    // The prompt was still answered on the way out: once.
    let answers: Vec<&Value> = seen.iter().filter(|m| m["id"] == prompt).collect();
    assert_eq!(answers.len(), 1, "{seen:#?}");
}

/// The same protocol on a real sandbox: the session's directories are mounted at their own
/// paths with their modes, and the sandbox is gone when the process ends. Needs Docker, the
/// pinned template image in the default state root and a musl `crabd`:
///
/// ```sh
/// cargo test -p sandcrab-agent --test acp -- --ignored
/// ```
///
/// Env: `SANDCRAB_CRABD` (default: the build path), `SANDCRAB_AGENT_E2E_TEMPLATE` (default `base`).
#[cfg(feature = "docker")]
mod docker {
    use super::*;

    /// `sandcrab-agent acp` on the Docker backend, in `dirs`' work directory.
    ///
    /// With `state`, that is the state root, and only the template pins come from the
    /// default one. Orphans are looked for per state root, so a
    /// test that leaves one, and the process that removes it, touch nobody else's sandboxes.
    pub fn agent(dirs: &Dirs, model_url: &str, state: Option<&std::path::Path>) -> Agent {
        agent_with(dirs, model_url, state, &[])
    }

    /// [`agent`] with more flags of `acp`, as the leader of a process group of its own (so
    /// a test can kill the group, as a host does).
    pub fn agent_with(
        dirs: &Dirs,
        model_url: &str,
        state: Option<&std::path::Path>,
        flags: &[&str],
    ) -> Agent {
        use std::os::unix::process::CommandExt as _;
        let repo = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
        let crabd = std::env::var_os("SANDCRAB_CRABD")
            .filter(|v| !v.is_empty())
            .map_or_else(|| sandcrab_core::crabd_build_path(&repo), PathBuf::from);
        assert!(crabd.is_file(), "crabd not found at {}", crabd.display());
        let template =
            std::env::var("SANDCRAB_AGENT_E2E_TEMPLATE").unwrap_or_else(|_| "base".into());
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_sandcrab-agent"));
        cmd.env_clear()
            .env("ANTHROPIC_API_KEY", "k")
            .env("ANTHROPIC_BASE_URL", model_url)
            .env(
                "SANDCRAB_AGENT_SESSIONS_DIR",
                dirs.root.join("state/sessions"),
            )
            .env("SANDCRAB_BACKEND", "docker")
            .env("RUST_LOG", "info")
            .current_dir(dirs.root.join("work"))
            .arg("--template")
            .arg(&template)
            .arg("--templates-dir")
            .arg(repo.join("templates"))
            .arg("--crabd")
            .arg(&crabd)
            .args(["acp", "--mode", "auto"])
            .args(flags)
            .process_group(0);
        // The default state root (the template pins live there) and the Docker socket.
        for k in [
            "HOME",
            "PATH",
            "DOCKER_HOST",
            "SANDCRAB_HOME",
            "SANDCRAB_TEMPLATE_PINS",
        ] {
            if let Some(v) = std::env::var_os(k) {
                cmd.env(k, v);
            }
        }
        if let Some(state) = state {
            let pins = std::env::var_os("SANDCRAB_TEMPLATE_PINS").map_or_else(
                || {
                    sandcrab_core::default_state_root()
                        .expect("a state root")
                        .join("template-pins")
                },
                PathBuf::from,
            );
            cmd.env("SANDCRAB_TEMPLATE_PINS", pins)
                .env("SANDCRAB_HOME", state);
        }
        let mut a = Agent::run(cmd);
        // A sandbox takes its time to start and to stop.
        a.wait = Duration::from_secs(120);
        a
    }

    /// Ids of the Sandcrab containers, running or not, that mount `dir`.
    pub fn containers_mounting(dir: &str) -> Vec<String> {
        let ps = Command::new("docker")
            .args(["ps", "-a", "--no-trunc"])
            .args(["--filter", "label=sandcrab.managed=true"])
            .args(["--format", "{{.ID}}\t{{.Mounts}}"])
            .output()
            .unwrap();
        assert!(ps.status.success(), "docker ps failed");
        String::from_utf8_lossy(&ps.stdout)
            .lines()
            .filter(|l| l.contains(dir))
            .filter_map(|l| l.split('\t').next().map(str::to_owned))
            .collect()
    }

    /// Removes what a failed test left: only the containers that mount this test's directory.
    pub struct Cleanup(pub String);

    impl Drop for Cleanup {
        fn drop(&mut self) {
            for id in containers_mounting(&self.0) {
                let _ = Command::new("docker").args(["rm", "-f", &id]).output();
            }
        }
    }

    /// A session whose sandbox is up (a command ran in it) and whose turn is still running.
    pub fn session_in_a_turn(a: &mut Agent, dirs: &Dirs) -> String {
        a.initialize();
        let sid = a.new_session(dirs);
        a.request(
            "session/prompt",
            json!({"sessionId": sid, "prompt": [{"type": "text", "text": "go"}]}),
        );
        a.until("end of the command", |m| {
            let u = &m["params"]["update"];
            u["toolCallId"] == "t1" && u["status"] == "completed"
        });
        sid
    }

    /// A command, then a request that never ends.
    pub fn busy_model() -> Model {
        Model::start(vec![
            Step::Reply(
                vec![tool_use("t1", "bash", json!({"command": "echo up"}))],
                "tool_use",
            ),
            Step::Stall,
        ])
    }
}

#[cfg(feature = "docker")]
#[test]
#[ignore = "needs Docker, template images and a musl crabd"]
fn a_session_runs_in_a_docker_sandbox_on_its_own_directories() {
    let dirs = Dirs::new();
    std::fs::write(dirs.root.join("skills/skill.md"), "use the force\n").unwrap();
    let (work, skills) = (dirs.path("work"), dirs.path("skills"));
    let script = format!(
        "pwd; echo made > out.txt; cat {skills}/skill.md; \
         touch {skills}/nope 2>/dev/null && echo WROTE || echo READ-ONLY"
    );
    let model = Model::start(vec![
        Step::Reply(
            vec![tool_use("t1", "bash", json!({"command": script}))],
            "tool_use",
        ),
        Step::Reply(
            vec![tool_use(
                "t2",
                "file_edit",
                json!({"path": "out.txt", "old_string": "made", "new_string": "edited"}),
            )],
            "tool_use",
        ),
        Step::Reply(vec![text("done")], "end_turn"),
    ]);
    let _cleanup = docker::Cleanup(work.clone());
    let mut a = docker::agent(&dirs, &model.url, None);
    a.initialize();
    let new = a.ok(
        "session/new",
        json!({
            "cwd": work,
            "additionalDirectories": [skills],
            "mcpServers": [],
            "_meta": {"sandcrab": {"readOnlyDirectories": [skills]}},
        }),
    );
    let sid = new["sessionId"].as_str().unwrap().to_owned();
    let r = a.call(
        "session/prompt",
        json!({"sessionId": sid, "prompt": [{"type": "text", "text": "go"}]}),
    );
    assert_eq!(
        r["result"]["stopReason"],
        "end_turn",
        "{r}\n{}",
        a.stderr.lock().unwrap()
    );
    let updates = a.updates();
    assert_tool_calls_paired(&updates);
    let out = updates
        .iter()
        .find(|u| u["toolCallId"] == "t1" && u["status"] == "completed")
        .unwrap_or_else(|| panic!("{updates:#?}"))["rawOutput"]["stdout"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(out, format!("{work}\nuse the force\nREAD-ONLY\n"));
    let edit = updates
        .iter()
        .find(|u| u["toolCallId"] == "t2" && u["status"] == "completed")
        .unwrap_or_else(|| panic!("{updates:#?}"));
    assert_eq!(edit["content"][0]["path"], format!("{work}/out.txt"));
    // Live on the host, at the same path.
    assert_eq!(
        std::fs::read_to_string(dirs.root.join("work/out.txt")).unwrap(),
        "edited\n"
    );
    assert!(!dirs.root.join("skills/nope").exists());
    // The check below can see a sandbox: this one is there now.
    assert_eq!(docker::containers_mounting(&work).len(), 1);

    let (code, stderr, _) = a.finish();
    assert_eq!(code, 0, "{stderr}");
    // Its sandbox went with it.
    let left = docker::containers_mounting(&work);
    assert!(left.is_empty(), "a container still mounts {work}: {left:?}");
}

/// `session/cancel` reaches the sandbox: the command that was running is stopped there, not
/// just forgotten here, and the session goes on.
#[cfg(feature = "docker")]
#[test]
#[ignore = "needs Docker, template images and a musl crabd"]
fn session_cancel_stops_the_command_in_the_docker_sandbox() {
    let dirs = Dirs::new();
    let work = dirs.path("work");
    let _cleanup = docker::Cleanup(work.clone());
    let count = "cat /proc/[0-9]*/comm 2>/dev/null | grep -c '^sleep$'; true";
    let model = Model::start(vec![
        Step::Reply(
            vec![tool_use("t1", "bash", json!({"command": "echo up"}))],
            "tool_use",
        ),
        Step::Reply(
            vec![tool_use("t2", "bash", json!({"command": "sleep 31337"}))],
            "tool_use",
        ),
        // The next prompt.
        Step::Reply(
            vec![tool_use("t3", "bash", json!({"command": count}))],
            "tool_use",
        ),
        Step::Reply(vec![text("done")], "end_turn"),
    ]);
    let mut a = docker::agent(&dirs, &model.url, Some(&dirs.root.join("state")));
    a.initialize();
    let sid = a.new_session(&dirs);
    let say = json!({"sessionId": sid, "prompt": [{"type": "text", "text": "go"}]});
    let prompt = a.request("session/prompt", say.clone());
    a.until("start of the long command", |m| {
        let u = &m["params"]["update"];
        u["toolCallId"] == "t2" && u["sessionUpdate"] == "tool_call"
    });
    // Let it really start in the guest.
    std::thread::sleep(Duration::from_secs(2));
    let t = Instant::now();
    a.notify("session/cancel", json!({"sessionId": sid}));
    let r = a.response(prompt);
    let took = t.elapsed();
    eprintln!("session/cancel to the prompt answer: {took:?}");
    assert_eq!(r["result"]["stopReason"], "cancelled", "{r}");
    assert!(took < Duration::from_secs(10), "{took:?}");
    assert_tool_calls_paired(&a.updates());

    let r = a.call("session/prompt", say);
    assert_eq!(r["result"]["stopReason"], "end_turn", "{r}");
    let out = a
        .updates()
        .iter()
        .find(|u| u["toolCallId"] == "t3" && u["status"] == "completed")
        .unwrap_or_else(|| panic!("{:#?}", a.updates()))["rawOutput"]["stdout"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(out.trim(), "0", "a `sleep` is still running in the sandbox");
    let (code, stderr, _) = a.finish();
    assert_eq!(code, 0, "{stderr}");
    assert!(docker::containers_mounting(&work).is_empty());
}

/// What a host does to stop the agent: SIGTERM, in the middle of a turn. The sandbox is
/// destroyed before the process ends, and the process ends soon.
#[cfg(feature = "docker")]
#[test]
#[ignore = "needs Docker, template images and a musl crabd"]
fn a_termination_signal_destroys_the_docker_sandbox() {
    let dirs = Dirs::new();
    let work = dirs.path("work");
    let _cleanup = docker::Cleanup(work.clone());
    let model = docker::busy_model();
    let mut a = docker::agent(&dirs, &model.url, Some(&dirs.root.join("state")));
    docker::session_in_a_turn(&mut a, &dirs);
    assert_eq!(docker::containers_mounting(&work).len(), 1);

    let t = Instant::now();
    let killed = Command::new("kill")
        .args(["-TERM", &a.child.id().to_string()])
        .status()
        .unwrap();
    assert!(killed.success());
    let status = a.child.wait().unwrap();
    let took = t.elapsed();
    eprintln!("SIGTERM to exit, sandbox destroyed: {took:?}");
    assert_eq!(status.code(), Some(143), "{}", a.stderr.lock().unwrap());
    let left = docker::containers_mounting(&work);
    assert!(left.is_empty(), "a container still mounts {work}: {left:?}");
    assert!(took < Duration::from_secs(10), "{took:?}");
}

/// What the host really does: SIGTERM, and SIGKILL a moment later, sooner than a container
/// takes to go. The destroy was asked of Docker when the first signal arrived, and Docker
/// finishes it without the process. (Not a guarantee: a process killed before it could ask
/// leaves its container to the next start, see the next test.)
#[cfg(feature = "docker")]
#[test]
#[ignore = "needs Docker, template images and a musl crabd"]
fn sigterm_then_sigkill_soon_after_still_removes_the_container() {
    let dirs = Dirs::new();
    let work = dirs.path("work");
    let _cleanup = docker::Cleanup(work.clone());
    let model = docker::busy_model();
    let mut a = docker::agent(&dirs, &model.url, Some(&dirs.root.join("state")));
    docker::session_in_a_turn(&mut a, &dirs);
    assert_eq!(docker::containers_mounting(&work).len(), 1);

    let t = Instant::now();
    let pid = a.child.id().to_string();
    assert!(
        Command::new("kill")
            .args(["-TERM", &pid])
            .status()
            .unwrap()
            .success()
    );
    std::thread::sleep(Duration::from_millis(400));
    let still_running = a.child.try_wait().unwrap().is_none();
    let _ = a.child.kill();
    a.child.wait().unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    while !docker::containers_mounting(&work).is_empty() {
        assert!(Instant::now() < deadline, "the container is still there");
        std::thread::sleep(Duration::from_millis(100));
    }
    eprintln!(
        "SIGTERM, SIGKILL after 400 ms (process still running then: {still_running}); \
         container gone after {:?}",
        t.elapsed()
    );
}

/// M1 of the review. SIGKILL of the whole process group, as a host does it: the process can
/// destroy nothing, and no other `sandcrab-agent` is started. Its sandbox, which mounts the
/// session's directory read-write, is removed all the same, by the orphan watcher the
/// process started; the sandbox of a process that is alive on the same state root stays.
#[cfg(feature = "docker")]
#[test]
#[ignore = "needs Docker, template images and a musl crabd"]
fn a_killed_process_does_not_leave_its_sandbox_running() {
    let dirs = Dirs::new();
    let work = dirs.path("work");
    let _cleanup = docker::Cleanup(work.clone());
    let model = docker::busy_model();
    let state = dirs.root.join("state");
    let mut killed = docker::agent(&dirs, &model.url, Some(&state));
    docker::session_in_a_turn(&mut killed, &dirs);
    assert_eq!(docker::containers_mounting(&work).len(), 1);

    let other = Dirs::new();
    let other_work = other.path("work");
    let _other_cleanup = docker::Cleanup(other_work.clone());
    let other_model = docker::busy_model();
    let mut alive = docker::agent(&other, &other_model.url, Some(&state));
    docker::session_in_a_turn(&mut alive, &other);
    let survivor = docker::containers_mounting(&other_work);
    assert_eq!(survivor.len(), 1, "{survivor:?}");

    // What the watcher costs while it waits.
    let pid = killed.child.id();
    let watchers = Command::new("ps")
        .args(["-eo", "pid=,ppid=,rss=,args="])
        .output()
        .unwrap();
    let watchers = String::from_utf8_lossy(&watchers.stdout).into_owned();
    let watcher: Vec<&str> = watchers
        .lines()
        .filter(|l| l.contains("reap-on-exit") && l.contains(&format!("--owner-pid {pid}")))
        .collect();
    assert_eq!(watcher.len(), 1, "one watcher per process: {watcher:?}");
    eprintln!(
        "the watcher (pid, ppid, rss in KiB, command): {}",
        watcher[0].trim()
    );

    let t = Instant::now();
    let sent = Command::new("kill")
        .args(["-9", "--", &format!("-{pid}")])
        .status()
        .unwrap();
    assert!(sent.success());
    killed.child.wait().unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while !docker::containers_mounting(&work).is_empty() {
        assert!(
            Instant::now() < deadline,
            "the sandbox of a killed process is still there"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    eprintln!(
        "kill -9 of the process group to container removed: {:?}",
        t.elapsed()
    );

    assert_eq!(docker::containers_mounting(&other_work), survivor);
    let (code, stderr, _) = alive.finish();
    assert_eq!(code, 0, "{stderr}");
    assert!(docker::containers_mounting(&other_work).is_empty());
}

/// What a host's stop does after the kill: SIGKILL of the agent's process group, then a
/// termination signal to every process the user has left, which includes the watcher (it
/// is in a session of its own). The watcher finishes its one job all the same, and is gone
/// within its bound.
#[cfg(feature = "docker")]
#[test]
#[ignore = "needs Docker, template images and a musl crabd"]
fn a_termination_sweep_after_the_kill_does_not_stop_the_watcher() {
    /// The watcher's bound after the owner is gone (`REAP_DEADLINE`), and some room for
    /// the polling here.
    const BOUND: Duration = Duration::from_secs(32);

    let dirs = Dirs::new();
    let work = dirs.path("work");
    let _cleanup = docker::Cleanup(work.clone());
    let model = docker::busy_model();
    let state = dirs.root.join("state");
    let mut killed = docker::agent(&dirs, &model.url, Some(&state));
    docker::session_in_a_turn(&mut killed, &dirs);
    assert_eq!(docker::containers_mounting(&work).len(), 1);

    let pid = killed.child.id();
    let ps = Command::new("ps")
        .args(["-eo", "pid=,args="])
        .output()
        .unwrap();
    let ps = String::from_utf8_lossy(&ps.stdout).into_owned();
    let watchers: Vec<&str> = ps
        .lines()
        .filter(|l| l.contains("reap-on-exit") && l.contains(&format!("--owner-pid {pid}")))
        .collect();
    assert_eq!(watchers.len(), 1, "one watcher per process: {watchers:?}");
    let watcher = watchers[0].split_whitespace().next().unwrap().to_owned();
    // Gone, or dead and not yet collected by whoever inherited it.
    let watcher_exited = || {
        let out = Command::new("ps")
            .args(["-o", "stat=", "-p", &watcher])
            .output()
            .unwrap();
        let stat = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        stat.is_empty() || stat.starts_with('Z')
    };
    assert!(!watcher_exited(), "the watcher runs while its owner does");

    let t = Instant::now();
    let sent = Command::new("kill")
        .args(["-9", "--", &format!("-{pid}")])
        .status()
        .unwrap();
    assert!(sent.success());
    // At once, not after the agent was waited for: the sweep does not wait either.
    // Only the first is known to arrive: a watcher that a signal ends is gone for the next.
    for signal in ["-TERM", "-HUP", "-INT", "-QUIT"] {
        let sent = Command::new("kill")
            .args([signal, &watcher])
            .stderr(Stdio::null())
            .status()
            .unwrap();
        assert!(
            sent.success() || signal != "-TERM",
            "{signal} to the watcher {watcher}"
        );
    }
    killed.child.wait().unwrap();

    let deadline = t + BOUND;
    while !docker::containers_mounting(&work).is_empty() {
        assert!(
            Instant::now() < deadline,
            "the sandbox of a killed process is still there (watcher exited: {})",
            watcher_exited()
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    let removed = t.elapsed();
    while !watcher_exited() {
        assert!(Instant::now() < deadline, "the watcher is still running");
        std::thread::sleep(Duration::from_millis(50));
    }
    eprintln!(
        "kill -9 of the group, then TERM, HUP, INT and QUIT to the watcher: container \
         removed after {removed:?}, watcher gone after {:?}",
        t.elapsed()
    );
}

/// SIGKILL: the process can destroy nothing, and its container stays. The next
/// `sandcrab-agent acp` on the same state root removes it as it starts, before any session, and
/// leaves the sandboxes of processes that are alive.
#[cfg(feature = "docker")]
#[test]
#[ignore = "needs Docker, template images and a musl crabd"]
fn a_killed_process_leaves_a_sandbox_that_the_next_one_removes() {
    let dirs = Dirs::new();
    let work = dirs.path("work");
    let _cleanup = docker::Cleanup(work.clone());
    let model = docker::busy_model();
    let state = dirs.root.join("state");
    // Without the orphan watcher: this is the second line, for when that one is gone too.
    let mut killed = docker::agent_with(&dirs, &model.url, Some(&state), &["--no-orphan-watch"]);
    docker::session_in_a_turn(&mut killed, &dirs);
    let orphan = docker::containers_mounting(&work);
    assert_eq!(orphan.len(), 1, "{orphan:?}");

    // A second process on the same state root, alive: its sandbox must survive the sweep.
    let other = Dirs::new();
    let other_work = other.path("work");
    let _other_cleanup = docker::Cleanup(other_work.clone());
    let other_model = docker::busy_model();
    let mut alive = docker::agent(&other, &other_model.url, Some(&state));
    docker::session_in_a_turn(&mut alive, &other);
    let survivor = docker::containers_mounting(&other_work);
    assert_eq!(survivor.len(), 1, "{survivor:?}");

    killed.child.kill().unwrap(); // SIGKILL
    killed.child.wait().unwrap();
    std::thread::sleep(Duration::from_secs(2));
    assert_eq!(
        docker::containers_mounting(&work),
        orphan,
        "the container outlives a killed process: that is what the sweep is for"
    );

    // The next process: no session is opened, starting is enough.
    let idle = Model::start(vec![]);
    let t = Instant::now();
    let mut next = docker::agent(&dirs, &idle.url, Some(&state));
    next.initialize();
    let deadline = Instant::now() + Duration::from_secs(60);
    while !docker::containers_mounting(&work).is_empty() {
        assert!(
            Instant::now() < deadline,
            "the orphan is still there\n{}",
            next.stderr.lock().unwrap()
        );
        std::thread::sleep(Duration::from_millis(200));
    }
    eprintln!(
        "start of the next process to orphan removed: {:?}",
        t.elapsed()
    );
    assert_eq!(docker::containers_mounting(&other_work), survivor);
    let (code, stderr, _) = next.finish();
    assert_eq!(code, 0, "{stderr}");
    assert!(
        stderr.contains("removed 1 sandbox container(s)"),
        "{stderr}"
    );

    // The live one was not touched, and goes when its own process ends.
    assert_eq!(docker::containers_mounting(&other_work), survivor);
    let (code, stderr, _) = alive.finish();
    assert_eq!(code, 0, "{stderr}");
    assert!(docker::containers_mounting(&other_work).is_empty());
}

// ---------------------------------------------------------------- other providers

/// One Chat Completions stream: `deltas` as chunks, then the finish reason and the usage.
fn chat_sse(model: &str, deltas: &[Value], finish: &str, usage: &Value) -> String {
    let chunk = |delta: &Value, finish: Value| {
        let v = json!({
            "id": "c", "object": "chat.completion.chunk", "created": 0, "model": model,
            "choices": [{"index": 0, "delta": delta, "finish_reason": finish}],
        });
        format!("data: {v}\n\n")
    };
    let mut s: String = deltas.iter().map(|d| chunk(d, Value::Null)).collect();
    s += &chunk(&json!({"content": ""}), json!(finish));
    let last = json!({
        "id": "c", "object": "chat.completion.chunk", "created": 0, "model": model,
        "choices": [], "usage": usage,
    });
    s += &format!("data: {last}\n\ndata: [DONE]\n\n");
    s
}

fn usage_updates(a: &Agent) -> Vec<Value> {
    a.updates()
        .into_iter()
        .filter(|u| u["sessionUpdate"] == "usage_update")
        .collect()
}

/// The provider comes from the environment, as on the command line: an OpenAI-compatible
/// server at a base URL, the key in a variable the host named, a model id with a vendor
/// prefix; the `model` option switches the model on the same provider.
#[test]
fn an_openai_compatible_provider_is_selected_by_the_environment() {
    const KEY: &str = "sk-host-very-secret";
    const FIRST: &str = "openai/gpt-5.4-nano";
    const SECOND: &str = "vendor/other-model:free";
    let dirs = Dirs::new();
    let call = json!({"role": "assistant", "content": null, "tool_calls": [{
        "index": 0, "id": "call_1", "type": "function",
        "function": {"name": "file_read", "arguments": "{\"path\":\"a.txt\"}"},
    }]});
    let model = Model::start(vec![
        // No cost in the usage: none may be reported.
        Step::Raw(chat_sse(
            SECOND,
            &[call],
            "tool_calls",
            &json!({"prompt_tokens": 100, "completion_tokens": 7,
                    "prompt_tokens_details": {"cached_tokens": 60}}),
        )),
        Step::Raw(chat_sse(
            SECOND,
            &[json!({"role": "assistant", "content": "Read it."})],
            "stop",
            &json!({"prompt_tokens": 150, "completion_tokens": 3}),
        )),
        // The server says what it charged.
        Step::Raw(chat_sse(
            FIRST,
            &[json!({"role": "assistant", "content": "Again."})],
            "stop",
            &json!({"prompt_tokens": 200, "completion_tokens": 2, "cost": 0.000_041_6}),
        )),
    ]);
    let base = format!("{}/v1", model.url);
    let env = [
        ("SANDCRAB_AGENT_PROVIDER", "openai-compatible"),
        ("SANDCRAB_AGENT_BASE_URL", base.as_str()),
        ("SANDCRAB_AGENT_MODEL", FIRST),
        ("SANDCRAB_AGENT_API_KEY_ENV", "HOST_LLM_KEY"),
        ("HOST_LLM_KEY", KEY),
    ];
    let mut a = Agent::spawn_env(&dirs, &env, &["--mode", "auto"]);
    a.initialize();
    let new = a.ok(
        "session/new",
        json!({"cwd": dirs.path("work"), "mcpServers": []}),
    );
    let sid = new["sessionId"].as_str().unwrap().to_owned();
    let model_option = |r: &Value| {
        r["configOptions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|o| o["id"] == "model")
            .unwrap_or_else(|| panic!("{r}"))
            .clone()
    };
    let offered = model_option(&new);
    assert_eq!(offered["currentValue"], FIRST);
    // No Claude ids are offered on a provider that is not the Anthropic API.
    assert!(!offered.to_string().contains("claude-"), "{offered}");

    let r = a.ok(
        "session/set_config_option",
        json!({"sessionId": sid, "configId": "model", "value": SECOND}),
    );
    assert_eq!(model_option(&r)["currentValue"], SECOND);
    let say = |t: &str| json!({"sessionId": sid, "prompt": [{"type": "text", "text": t}]});
    let r = a.call("session/prompt", say("read a.txt"));
    assert_eq!(r["result"]["stopReason"], "end_turn", "{r}");
    // Uncached input: 40 of the first request, 150 of the second.
    assert_eq!(r["result"]["usage"]["inputTokens"], 190);
    assert_eq!(r["result"]["usage"]["outputTokens"], 10);
    assert_eq!(r["result"]["usage"]["cachedReadTokens"], 60);
    assert_tool_calls_paired(&a.updates());

    // The request went where the environment said, as that provider's API, with the key.
    let (heads, bodies) = (model.heads(), model.bodies());
    assert!(
        heads[0].starts_with("post /v1/chat/completions "),
        "{}",
        heads[0].lines().next().unwrap_or("")
    );
    assert!(heads[0].contains(&format!("authorization: bearer {KEY}")));
    assert_eq!(bodies[0]["model"], SECOND);
    assert_eq!(bodies[1]["model"], SECOND);
    assert!(bodies[0]["tools"].is_array());
    // The tool result went back in the Chat Completions shape.
    assert!(
        bodies[1]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["role"] == "tool" && m["tool_call_id"] == "call_1"),
        "{}",
        bodies[1]["messages"]
    );

    // Usage is reported; a cost is not, as long as nobody knows it.
    let usage = usage_updates(&a);
    assert_eq!(usage.len(), 2, "{usage:#?}");
    for u in &usage {
        assert!(u.get("cost").is_none(), "{u}");
        assert_eq!(u["_meta"]["sandcrab"]["costKnown"], false);
        assert_eq!(u["_meta"]["sandcrab"]["model"], SECOND);
    }
    assert_eq!(usage[0]["used"], 107);
    assert_eq!(
        usage[0]["_meta"]["sandcrab"]["usage"],
        json!({"inputTokens": 40, "outputTokens": 7, "cachedReadTokens": 60,
               "cachedWriteTokens": 0, "totalTokens": 107})
    );
    assert_eq!(
        usage[1]["_meta"]["sandcrab"]["usage"],
        json!({"inputTokens": 150, "outputTokens": 3, "cachedReadTokens": 0,
               "cachedWriteTokens": 0, "totalTokens": 153})
    );

    // Back to the first model, whose server reports what it charged. The session's total
    // stays unknown, because the other model's share is.
    a.ok(
        "session/set_config_option",
        json!({"sessionId": sid, "configId": "model", "value": FIRST}),
    );
    let r = a.call("session/prompt", say("again"));
    assert_eq!(r["result"]["stopReason"], "end_turn", "{r}");
    assert_eq!(model.bodies()[2]["model"], FIRST);
    let last = usage_updates(&a).pop().unwrap();
    assert!(last.get("cost").is_none(), "{last}");
    assert_eq!(last["_meta"]["sandcrab"]["costKnown"], false);

    let (code, stderr, seen) = a.finish();
    assert_eq!(code, 0, "{stderr}");
    // The provider is announced on stderr; the key is nowhere.
    assert!(
        stderr.contains("provider openai-compatible") && stderr.contains("key from $HOST_LLM_KEY"),
        "{stderr}"
    );
    assert!(!stderr.contains(KEY), "{stderr}");
    assert!(!format!("{seen:?}").contains(KEY));

    // The session is stored with its provider: a process on another provider cannot take
    // it over (a history is not portable between wire APIs).
    let resume = json!({"sessionId": sid, "cwd": dirs.path("work"), "mcpServers": []});
    let mut b = Agent::spawn(&dirs, None, Some("k"), &[]);
    b.initialize();
    let r = b.call("session/resume", resume.clone());
    assert_eq!(r["error"]["code"], -32602, "{r}");
    assert_eq!(r["error"]["data"]["kind"], "provider_mismatch");
    assert!(
        r["error"]["message"]
            .as_str()
            .unwrap()
            .contains("ran on provider openai-compatible"),
        "{r}"
    );
    assert_eq!(b.finish().0, 0);
    // The same provider can, and goes on with the model the session used last.
    let mut b = Agent::spawn_env(&dirs, &env, &[]);
    b.initialize();
    let r = b.ok("session/resume", resume);
    assert!(model_option(&r)["currentValue"].is_string());
    assert_eq!(b.finish().0, 0);
}

/// `openai` is the Responses API with `OPENAI_API_KEY`: selected by the same variables, and
/// the request goes to `/responses`.
#[test]
fn the_openai_provider_speaks_the_responses_api() {
    const KEY: &str = "sk-openai-very-secret";
    let dirs = Dirs::new();
    let model = Model::start(vec![Step::Raw(
        include_str!("fixtures/openai-responses/synthetic/final_text.sse").to_owned(),
    )]);
    let base = format!("{}/v1", model.url);
    let env = [
        ("SANDCRAB_AGENT_PROVIDER", "openai"),
        ("SANDCRAB_AGENT_BASE_URL", base.as_str()),
        ("SANDCRAB_AGENT_MODEL", "gpt-fixture"),
        ("OPENAI_API_KEY", KEY),
    ];
    let mut a = Agent::spawn_env(&dirs, &env, &["--mode", "auto"]);
    a.initialize();
    let sid = a.new_session(&dirs);
    let r = a.call(
        "session/prompt",
        json!({"sessionId": sid, "prompt": [{"type": "text", "text": "what is there?"}]}),
    );
    assert_eq!(r["result"]["stopReason"], "end_turn", "{r}");
    let said: String = a
        .updates()
        .iter()
        .filter(|u| u["sessionUpdate"] == "agent_message_chunk")
        .filter_map(|u| u["content"]["text"].as_str())
        .collect();
    assert!(said.contains("`/work` holds"), "{said}");
    let heads = model.heads();
    assert!(
        heads[0].starts_with("post /v1/responses "),
        "{}",
        heads[0].lines().next().unwrap_or("")
    );
    assert!(heads[0].contains(&format!("authorization: bearer {KEY}")));
    assert_eq!(model.bodies()[0]["model"], "gpt-fixture");
    let (code, stderr, seen) = a.finish();
    assert_eq!(code, 0, "{stderr}");
    assert!(stderr.contains("provider openai"), "{stderr}");
    assert!(!stderr.contains(KEY) && !format!("{seen:?}").contains(KEY));

    // Without its key: the error names OPENAI_API_KEY.
    let mut a = Agent::spawn_env(&dirs, &env[..3], &[]);
    a.initialize();
    let r = a.call(
        "session/new",
        json!({"cwd": dirs.path("work"), "mcpServers": []}),
    );
    assert_eq!(r["error"]["code"], -32000, "{r}");
    assert!(
        r["error"]["message"]
            .as_str()
            .unwrap()
            .contains("OPENAI_API_KEY")
    );
    assert_eq!(a.finish().0, 0);
}

/// A provider that can never work is said at once, on stderr, not session by session.
/// A host that lets this process reach the model only through its egress proxy names it
/// with `HTTPS_PROXY`, credentials in the URL: the model client tunnels through the proxy
/// and sends them as Basic `Proxy-Authorization` (reqwest reads the variable itself; see
/// `llm::http`).
#[test]
fn the_model_is_reached_through_an_https_proxy_with_basic_credentials() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let proxy = format!("http://user:pass@{}", listener.local_addr().unwrap());
    let (tx, rx) = channel();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            let Some((head, _)) = read_request(&mut stream) else {
                continue;
            };
            let _ = tx.send(head);
            respond(&mut stream, "502 Bad Gateway", "", "");
        }
    });
    let dirs = Dirs::new();
    let mut a = Agent::spawn_env(
        &dirs,
        &[
            ("ANTHROPIC_API_KEY", "k"),
            ("ANTHROPIC_BASE_URL", "https://model.example.invalid"),
            ("HTTPS_PROXY", &proxy),
        ],
        &[],
    );
    a.initialize();
    let sid = a.new_session(&dirs);
    a.request(
        "session/prompt",
        json!({"sessionId": sid, "prompt": [{"type": "text", "text": "hi"}]}),
    );
    let head = rx.recv_timeout(WAIT).expect("the proxy was never asked");
    assert!(
        head.starts_with("connect model.example.invalid:443 http/1.1\r\n"),
        "{head}"
    );
    // base64("user:pass"); the head is lower-cased.
    assert!(
        head.contains("\r\nproxy-authorization: basic dxnlcjpwyxnz\r\n"),
        "{head}"
    );
}

#[test]
fn a_provider_that_cannot_be_settled_ends_the_process_with_the_reason() {
    let dirs = Dirs::new();
    for (env, reason) in [
        (
            vec![("SANDCRAB_AGENT_PROVIDER", "openai-compatible")],
            "needs a base URL",
        ),
        (
            vec![
                ("SANDCRAB_AGENT_PROVIDER", "openrouter"),
                ("OPENROUTER_API_KEY", "k"),
            ],
            "has no default model",
        ),
        (
            vec![("SANDCRAB_AGENT_PROVIDER", "bedrock")],
            "unknown provider",
        ),
        // Its opt-in is a flag for a person at a command line; a host cannot give it.
        (
            vec![
                ("SANDCRAB_AGENT_PROVIDER", "codex"),
                ("HOME", "/nonexistent"),
            ],
            "provider codex is not available in ACP mode",
        ),
        (
            vec![
                ("SANDCRAB_AGENT_PROVIDER", "openai"),
                ("OPENAI_API_KEY", "k"),
                ("SANDCRAB_AGENT_MODEL", "m"),
                ("SANDCRAB_AGENT_WIRE_API", "chat"),
            ],
            "speaks the responses API only",
        ),
        (
            vec![("ANTHROPIC_API_KEY", "k"), ("OPENROUTER_API_KEY", "k")],
            "more than one API key",
        ),
    ] {
        let mut a = Agent::spawn_env(&dirs, &env, &[]);
        let code = a.wait_exit();
        let stderr = a.stderr.lock().unwrap().clone();
        assert_eq!(code, 1, "{env:?}: {stderr}");
        assert!(stderr.contains(reason), "{env:?}: {stderr}");
    }
}

#[test]
fn host_ownership_is_validated_before_initialize_settles() {
    let dirs = Dirs::new();
    let mut agent = Agent::spawn(&dirs, None, Some("test-key"), &[]);
    let params = |names: Value| json!({"protocolVersion":1,"clientCapabilities":{"_meta":{"sandcrab":{"hostOwned":names}}}});
    for names in [
        json!(false),
        json!([1]),
        json!(["none"]),
        json!(["unknown"]),
    ] {
        let r = agent.call("initialize", params(names));
        assert_eq!(r["error"]["code"], -32602);
    }
    let r = agent.call("initialize", params(json!(["isolation"])));
    assert_eq!(r["error"]["data"]["kind"], "host_mode_violation");
    let r = agent.ok("initialize", params(json!(["sessions", "compaction"])));
    let caps = &r["agentCapabilities"];
    assert_eq!(caps["loadSession"], false);
    assert!(caps["sessionCapabilities"].get("resume").is_none());
    assert_eq!(
        caps["_meta"]["sandcrab"]["hostOwned"],
        json!(["compaction", "sessions"])
    );
    assert!(
        agent
            .call("initialize", params(json!([])))
            .get("error")
            .is_some()
    );
    assert!(
        agent
            .call(
                "session/resume",
                json!({"sessionId":"absent","cwd":dirs.path("work")})
            )
            .get("error")
            .is_some()
    );
    assert_eq!(agent.finish().0, 0);
}

/// `hostOwned: null` is the same as no `hostOwned` at all: the client owns nothing.
#[test]
fn a_null_host_ownership_is_not_sent() {
    let dirs = Dirs::new();
    let mut agent = Agent::spawn(&dirs, None, Some("test-key"), &[]);
    let r = agent.ok(
        "initialize",
        json!({"protocolVersion":1,"clientCapabilities":{"_meta":{"sandcrab":{"hostOwned":null}}}}),
    );
    let caps = &r["agentCapabilities"];
    assert_eq!(caps["_meta"]["sandcrab"]["hostOwned"], json!([]));
    assert_eq!(caps["loadSession"], true);
    assert_eq!(agent.finish().0, 0);
}

/// `clientCapabilities.session.compaction: {}` is read at `initialize` and echoed as
/// `compactionUpdates`; omitted, `null`, another type, or host-owned compaction is `false`.
#[test]
fn the_clients_compaction_capability_is_kept_per_connection() {
    let dirs = Dirs::new();
    let cases = [
        (json!({"session":{"compaction":{}}}), true),
        (json!({"session":{"compaction":{"x":1}}}), true),
        (json!({}), false),
        (json!({"session":{}}), false),
        (json!({"session":{"compaction":null}}), false),
        (json!({"session":{"compaction":true}}), false),
        (
            json!({"session":{"compaction":{}},"_meta":{"sandcrab":{"hostOwned":["compaction"]}}}),
            false,
        ),
    ];
    for (client, want) in cases {
        let mut agent = Agent::spawn(&dirs, None, Some("test-key"), &[]);
        let r = agent.ok(
            "initialize",
            json!({"protocolVersion":1,"clientCapabilities":client}),
        );
        assert_eq!(
            r["agentCapabilities"]["_meta"]["sandcrab"]["compactionUpdates"],
            json!(want),
            "{client}"
        );
        assert_eq!(agent.finish().0, 0);
    }
}

#[test]
fn wire_compaction_respects_explicit_threshold_from_either_env_spelling() {
    for key in ["SANDCRAB_AGENT_COMPACT_AT", "CRABAGENT_COMPACT_AT"] {
        let dirs = Dirs::new();
        let mut agent = Agent::spawn_env(
            &dirs,
            &[(key, "50"), ("ANTHROPIC_API_KEY", "test-key")],
            &[],
        );
        let r=agent.call("initialize",json!({"protocolVersion":1,"clientCapabilities":{"_meta":{"sandcrab":{"hostOwned":["compaction"]}}}}));
        assert_eq!(r["error"]["data"]["kind"], "host_mode_conflict");
        assert_eq!(agent.finish().0, 0);
    }
}

#[test]
fn wire_owned_sessions_write_no_journal_after_a_turn() {
    let dirs = Dirs::new();
    let model = Model::start(vec![Step::Reply(vec![text("Done.")], "end_turn")]);
    let mut a = Agent::spawn(&dirs, Some(&model.url), Some("test-key"), &[]);
    a.ok("initialize",json!({"protocolVersion":1,"clientCapabilities":{"_meta":{"sandcrab":{"hostOwned":["sessions"]}}}}));
    let sid = a.new_session(&dirs);
    a.ok(
        "session/prompt",
        json!({"sessionId":sid,"prompt":[{"type":"text","text":"hello"}]}),
    );
    a.ok("session/close", json!({"sessionId":sid}));
    let resume = a.call(
        "session/resume",
        json!({"sessionId":sid,"cwd":dirs.path("work"),"mcpServers":[]}),
    );
    assert!(resume.get("error").is_some());
    assert_eq!(a.finish().0, 0);
    let journals = dirs.root.join("state/agent/sessions");
    assert!(
        journals
            .read_dir()
            .map_or(!journals.exists(), |mut entries| entries.next().is_none())
    );
}

// ---------------------------------------------------------------- skills (#38)

fn write_skill(root: &std::path::Path, name: &str, description: &str, body: &str) {
    let d = root.join(".agents/skills").join(name);
    std::fs::create_dir_all(&d).unwrap();
    std::fs::write(
        d.join("SKILL.md"),
        format!("---\nname: {name}\ndescription: {description}\n---\n{body}\n"),
    )
    .unwrap();
}

/// The text blocks of the last user message of a request body.
fn last_user_blocks(body: &Value) -> Vec<String> {
    let m = body["messages"].as_array().unwrap().last().unwrap().clone();
    assert_eq!(m["role"], "user", "{m}");
    match &m["content"] {
        Value::String(s) => vec![s.clone()],
        blocks => blocks
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|b| b["text"].as_str().map(str::to_owned))
            .collect(),
    }
}

fn say(a: &mut Agent, sid: &str, text: &str) {
    let r = a.call(
        "session/prompt",
        json!({"sessionId": sid, "prompt": [{"type": "text", "text": text}]}),
    );
    assert_eq!(r["result"]["stopReason"], "end_turn", "{r}");
}

/// A skill root a host staged read-only in `additionalDirectories`, and the project's own
/// `.agents/skills`, give an index in the first user message: name, path, description,
/// never the body, and never the system prompt. Skills in `$HOME` and in the state root are
/// not read, although `skills` is not host-owned.
#[test]
fn a_staged_skill_root_gives_an_index_in_the_first_message_and_ambient_ones_are_not_read() {
    let dirs = Dirs::new();
    let (skills, work) = (dirs.root.join("skills"), dirs.root.join("work"));
    write_skill(&skills, "deploy", "Ship the app.", "BODY-OF-DEPLOY");
    write_skill(&work, "lint", "Tidy the code.", "BODY-OF-LINT");
    // Ambient places that must stay unread.
    let home = dirs.root.join("home");
    write_skill(&home, "from-home", "Ambient.", "BODY");
    let state_skills = dirs.root.join("state/agent/skills/from-state");
    std::fs::create_dir_all(&state_skills).unwrap();
    std::fs::write(
        state_skills.join("SKILL.md"),
        "---\ndescription: Ambient too.\n---\n",
    )
    .unwrap();

    let model = Model::start(vec![Step::Reply(vec![text("Hi.")], "end_turn")]);
    let home_s = home.display().to_string();
    let mut a = Agent::spawn_env(
        &dirs,
        &[
            ("ANTHROPIC_BASE_URL", &model.url),
            ("ANTHROPIC_API_KEY", "k"),
            ("HOME", &home_s),
        ],
        &[],
    );
    a.initialize();
    let r = a.ok(
        "session/new",
        json!({
            "cwd": dirs.path("work"),
            "additionalDirectories": [dirs.path("skills")],
            "mcpServers": [],
            "_meta": {"sandcrab": {"readOnlyDirectories": [dirs.path("skills")]}},
        }),
    );
    let sid = r["sessionId"].as_str().unwrap().to_owned();
    say(&mut a, &sid, "hello");
    let body = &model.bodies()[0];
    let blocks = last_user_blocks(body);
    let index = blocks
        .iter()
        .find(|b| b.starts_with("<available_skills>"))
        .unwrap_or_else(|| panic!("{blocks:?}"));
    assert!(index.ends_with("</available_skills>"));
    assert!(index.contains(&format!(
        "- deploy ({}/.agents/skills/deploy/SKILL.md): Ship the app.",
        dirs.path("skills")
    )));
    assert!(index.contains(&format!(
        "- lint ({}/.agents/skills/lint/SKILL.md): Tidy the code.",
        dirs.path("work")
    )));
    // The first directory named (the cwd) comes first; the bodies are not inlined.
    assert!(index.find("- lint").unwrap() < index.find("- deploy").unwrap());
    let all = body.to_string();
    for absent in ["BODY-OF-DEPLOY", "BODY-OF-LINT", "from-home", "from-state"] {
        assert!(!all.contains(absent), "{absent} reached the model");
    }
    // The index is a block of the user message, in front of the prompt; not the system.
    assert_eq!(blocks.last().unwrap(), "hello");
    assert!(!body["system"].to_string().contains("available_skills"));
    assert!(!body["system"].to_string().contains("Ship the app."));
    assert_eq!(a.finish().0, 0);
}

/// A resume with the same skills adds nothing (the cached history stays as it is); after a
/// skill is edited, added or removed it adds one `<skills_updated>` block; and a load does
/// not replay either block.
#[test]
fn a_resume_tells_the_model_only_what_changed_in_the_skills() {
    let dirs = Dirs::new();
    let skills = dirs.root.join("skills");
    write_skill(&skills, "deploy", "Ship the app.", "b");
    let new = |a: &mut Agent| {
        let r = a.ok(
            "session/new",
            json!({"cwd": dirs.path("work"), "additionalDirectories": [dirs.path("skills")], "mcpServers": []}),
        );
        r["sessionId"].as_str().unwrap().to_owned()
    };
    let model = Model::start(vec![Step::Reply(vec![text("One.")], "end_turn")]);
    let mut a = Agent::spawn(&dirs, Some(&model.url), Some("k"), &[]);
    a.initialize();
    let sid = new(&mut a);
    say(&mut a, &sid, "first");
    assert!(
        last_user_blocks(&model.bodies()[0])
            .iter()
            .any(|b| b.starts_with("<available_skills>"))
    );
    assert_eq!(a.finish().0, 0);

    let resume = |a: &mut Agent| {
        a.ok(
            "session/resume",
            json!({"sessionId": sid, "cwd": dirs.path("work"), "additionalDirectories": [dirs.path("skills")], "mcpServers": []}),
        );
    };
    // Same skills: only the resume note goes with the prompt.
    let model = Model::start(vec![Step::Reply(vec![text("Two.")], "end_turn")]);
    let mut a = Agent::spawn(&dirs, Some(&model.url), Some("k"), &[]);
    a.initialize();
    resume(&mut a);
    say(&mut a, &sid, "second");
    let blocks = last_user_blocks(&model.bodies()[0]);
    assert_eq!(blocks.len(), 2, "{blocks:?}");
    assert!(blocks[0].starts_with("[This session was resumed"));
    assert!(!model.bodies()[0].to_string().contains("skills_updated"));
    assert_eq!(a.finish().0, 0);

    // An edited description, a new skill.
    write_skill(&skills, "deploy", "Ship it to prod.", "b");
    write_skill(&skills, "audit", "Check licences.", "b");
    let model = Model::start(vec![Step::Reply(vec![text("Three.")], "end_turn")]);
    let mut a = Agent::spawn(&dirs, Some(&model.url), Some("k"), &[]);
    a.initialize();
    resume(&mut a);
    say(&mut a, &sid, "third");
    let blocks = last_user_blocks(&model.bodies()[0]);
    assert_eq!(blocks.len(), 3, "{blocks:?}");
    assert!(blocks[1].starts_with("<skills_updated>"), "{blocks:?}");
    assert!(blocks[1].contains("Ship it to prod.") && blocks[1].contains("Check licences."));
    // The old index is still in the history, byte for byte.
    assert!(model.bodies()[0].to_string().contains("Ship the app."));
    assert_eq!(a.finish().0, 0);

    // Told once: the same skills again add nothing. Then every skill is removed.
    let model = Model::start(vec![
        Step::Reply(vec![text("Four.")], "end_turn"),
        Step::Reply(vec![text("Five.")], "end_turn"),
    ]);
    let mut a = Agent::spawn(&dirs, Some(&model.url), Some("k"), &[]);
    a.initialize();
    resume(&mut a);
    say(&mut a, &sid, "fourth");
    assert_eq!(last_user_blocks(&model.bodies()[0]).len(), 2);
    assert_eq!(a.finish().0, 0);
    std::fs::remove_dir_all(skills.join(".agents")).unwrap();
    let model = Model::start(vec![Step::Reply(vec![text("Six.")], "end_turn")]);
    let mut a = Agent::spawn(&dirs, Some(&model.url), Some("k"), &[]);
    a.initialize();
    resume(&mut a);
    say(&mut a, &sid, "fifth");
    let blocks = last_user_blocks(&model.bodies()[0]);
    assert!(blocks[1].contains("No skills are available"), "{blocks:?}");
    assert_eq!(a.finish().0, 0);

    // A load replays what the user and the model said, not the skill blocks.
    let mut a = Agent::spawn(&dirs, None, Some("k"), &[]);
    a.initialize();
    a.ok(
        "session/load",
        json!({"sessionId": sid, "cwd": dirs.path("work"), "additionalDirectories": [dirs.path("skills")], "mcpServers": []}),
    );
    let said: Vec<String> = a
        .updates()
        .iter()
        .filter(|u| u["sessionUpdate"] == "user_message_chunk")
        .map(|u| u["content"]["text"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(said, ["first", "second", "third", "fourth", "fifth"]);
    assert_eq!(a.finish().0, 0);
}

/// With `skills` host-owned nothing is looked for and nothing is said about skills.
#[test]
fn host_owned_skills_are_not_discovered() {
    let dirs = Dirs::new();
    write_skill(&dirs.root.join("skills"), "deploy", "Ship the app.", "b");
    write_skill(&dirs.root.join("work"), "lint", "Tidy.", "b");
    let model = Model::start(vec![Step::Reply(vec![text("Hi.")], "end_turn")]);
    let mut a = Agent::spawn(&dirs, Some(&model.url), Some("k"), &[]);
    a.ok(
        "initialize",
        json!({"protocolVersion":1,"clientCapabilities":{"_meta":{"sandcrab":{"hostOwned":["skills"]}}}}),
    );
    let r = a.ok(
        "session/new",
        json!({"cwd": dirs.path("work"), "additionalDirectories": [dirs.path("skills")], "mcpServers": []}),
    );
    say(&mut a, r["sessionId"].as_str().unwrap(), "hello");
    let all = model.bodies()[0].to_string();
    for absent in ["available_skills", "Ship the app.", "Tidy."] {
        assert!(!all.contains(absent), "{absent}");
    }
    assert_eq!(a.finish().0, 0);
}

fn prompt_text_of(a: &mut Agent, sid: &str, text: &str) -> Value {
    a.call(
        "session/prompt",
        json!({"sessionId": sid, "prompt": [{"type": "text", "text": text}]}),
    )
}

/// `/compact` is a command, not a turn: no model request, `end_turn`, and a conversation
/// too short to compact is a normal end with a short message.
#[test]
fn compact_with_nothing_to_compact_ends_the_turn_normally_without_a_model_request() {
    for text in ["/compact", "  /compact  \n", "/compact the auth work"] {
        let dirs = Dirs::new();
        let model = Model::start(vec![]);
        let mut a = Agent::spawn(&dirs, Some(&model.url), Some("test-key"), &[]);
        a.initialize();
        let sid = a.new_session(&dirs);
        let r = prompt_text_of(&mut a, &sid, text);
        assert_eq!(r["result"]["stopReason"], "end_turn", "{text:?}: {r}");
        let ups = a.updates();
        let msg = ups
            .iter()
            .find(|u| u["sessionUpdate"] == "agent_message_chunk")
            .unwrap_or_else(|| panic!("no agent message: {ups:#?}"));
        assert!(
            msg["content"]["text"]
                .as_str()
                .unwrap()
                .starts_with("nothing to compact"),
            "{msg}"
        );
        assert!(model.bodies().is_empty(), "a model request was made");
        assert_eq!(a.finish().0, 0);
    }
}

/// The word elsewhere in a prompt is an ordinary prompt.
#[test]
fn a_prompt_that_only_mentions_compact_is_an_ordinary_turn() {
    for word in ["please /compact now", "/compaction", "/compactx"] {
        let dirs = Dirs::new();
        let model = Model::start(vec![Step::Reply(vec![text("ok")], "end_turn")]);
        let mut a = Agent::spawn(&dirs, Some(&model.url), Some("test-key"), &[]);
        a.initialize();
        let sid = a.new_session(&dirs);
        let r = prompt_text_of(&mut a, &sid, word);
        assert_eq!(r["result"]["stopReason"], "end_turn", "{word:?}: {r}");
        assert_eq!(model.bodies().len(), 1, "{word:?}");
        assert_eq!(a.finish().0, 0);
    }
}

/// While the host owns compaction, `/compact` is refused with today's error.
#[test]
fn compact_while_the_host_owns_compaction_is_refused() {
    let dirs = Dirs::new();
    let mut a = Agent::spawn(&dirs, None, Some("test-key"), &[]);
    a.ok(
        "initialize",
        json!({"protocolVersion":1,"clientCapabilities":{"_meta":{"sandcrab":{"hostOwned":["compaction"]}}}}),
    );
    let sid = a.new_session(&dirs);
    let r = prompt_text_of(&mut a, &sid, "/compact");
    assert_eq!(r["error"]["code"], -32600, "{r}");
    assert_eq!(r["error"]["message"], "compaction is owned by the host");
    assert_eq!(r["error"]["data"]["kind"], "host_owned");
    assert_eq!(a.finish().0, 0);
}

fn is_commands_update(u: &Value) -> bool {
    u["sessionUpdate"] == "available_commands_update"
}

fn command_updates(a: &Agent) -> Vec<Value> {
    a.updates()
        .into_iter()
        .filter(|u| u["sessionUpdate"] == "available_commands_update")
        .collect()
}

/// `compact` is listed once after the answer to session/new, load and resume, with or
/// without the client's compaction capability; not when the host owns compaction.
#[test]
fn the_compact_command_is_advertised_after_new_load_and_resume() {
    let want =
        json!([{"name":"compact","description":"Compact the conversation to free context window"}]);
    for caps in [json!({"session":{"compaction":{}}}), json!({})] {
        let dirs = Dirs::new();
        let model = Model::start(vec![Step::Reply(vec![text("hi")], "end_turn")]);
        let mut a = Agent::spawn(&dirs, Some(&model.url), Some("k"), &[]);
        a.ok(
            "initialize",
            json!({"protocolVersion":1,"clientCapabilities":caps}),
        );
        let id = a.request(
            "session/new",
            json!({"cwd": dirs.path("work"), "mcpServers": []}),
        );
        let r = a.response(id);
        let sid = r["result"]["sessionId"].as_str().unwrap().to_owned();
        // The update follows the answer, for the id the answer gave.
        let u = a.until("available_commands_update", |m| {
            m["params"]["update"]["sessionUpdate"] == "available_commands_update"
        });
        assert_eq!(u["params"]["sessionId"], sid);
        assert_eq!(u["params"]["update"]["availableCommands"], want);
        assert_eq!(command_updates(&a).len(), 1);
        // A stored session needs a turn.
        say(&mut a, &sid, "hello");
        a.ok("session/close", json!({"sessionId": sid}));

        for method in ["session/resume", "session/load"] {
            let id = a.request(
                method,
                json!({"sessionId": sid, "cwd": dirs.path("work"), "mcpServers": []}),
            );
            a.response(id);
            let n = command_updates(&a).len();
            let u = a.until("available_commands_update", |m| {
                m["params"]["update"]["sessionUpdate"] == "available_commands_update"
            });
            assert_eq!(u["params"]["sessionId"], sid, "{method}");
            assert_eq!(command_updates(&a).len(), n + 1, "{method}");
            a.ok("session/close", json!({"sessionId": sid}));
        }
        assert_eq!(a.finish().0, 0);
    }

    // Host-owned compaction: no other command, so none is listed.
    let dirs = Dirs::new();
    let mut a = Agent::spawn(&dirs, None, Some("k"), &[]);
    a.ok(
        "initialize",
        json!({"protocolVersion":1,"clientCapabilities":{"_meta":{"sandcrab":{"hostOwned":["compaction"]}}}}),
    );
    a.new_session(&dirs);
    assert!(a.next(Duration::from_millis(400)).is_none());
    assert!(command_updates(&a).is_empty());
    assert_eq!(a.finish().0, 0);
}

/// A session with `turns` long exchanges, then a model that answers one more request with a
/// summary. Returns the agent, the model and the session id.
fn a_long_conversation(dirs: &Dirs, caps: Value, turns: usize) -> (Agent, Model, String) {
    let summary = Step::Reply(
        vec![text(
            "<summary>The user and the agent talked at length.</summary>",
        )],
        "end_turn",
    );
    a_long_conversation_then(dirs, caps, turns, summary)
}

/// [`a_long_conversation`] whose summary request is answered by `summary`.
fn a_long_conversation_then(
    dirs: &Dirs,
    caps: Value,
    turns: usize,
    summary: Step,
) -> (Agent, Model, String) {
    let long = "lorem ipsum dolor sit amet ".repeat(400);
    let mut steps: Vec<Step> = (0..turns)
        .map(|_| Step::Reply(vec![text(&long)], "end_turn"))
        .collect();
    steps.push(summary);
    let model = Model::start(steps);
    let mut a = Agent::spawn(dirs, Some(&model.url), Some("k"), &[]);
    a.ok(
        "initialize",
        json!({"protocolVersion":1,"clientCapabilities":caps}),
    );
    let sid = a.new_session(dirs);
    for i in 0..turns {
        say(&mut a, &sid, &format!("question {i}: {long}"));
    }
    (a, model, sid)
}

fn compaction_updates(a: &Agent) -> Vec<Value> {
    a.updates()
        .into_iter()
        .filter(|u| u["sessionUpdate"] == "compaction_update")
        .collect()
}

/// With the capability: `in_progress` then `completed` with the four numbers, a
/// `usage_update` (no `_meta`) whose `used` is `tokensAfter` between them, and the model saw
/// only the summary request, not a turn.
#[test]
fn compact_with_the_capability_sends_compaction_updates_and_no_model_turn() {
    let dirs = Dirs::new();
    let (mut a, model, sid) = a_long_conversation(&dirs, json!({"session":{"compaction":{}}}), 5);
    let before = model.bodies().len();
    let r = prompt_text_of(&mut a, &sid, "/compact");
    assert_eq!(r["result"]["stopReason"], "end_turn", "{r}");
    // Exactly one request: the summary. No ordinary turn followed.
    assert_eq!(model.bodies().len(), before + 1);
    let ups = a.updates();
    let from = ups
        .iter()
        .position(|u| u["sessionUpdate"] == "compaction_update")
        .expect("a compaction_update");
    let tail = &ups[from..];
    // The summary request's own meter reading may sit in between; the meter after the
    // compaction comes last, right before `completed`.
    let k = kinds(tail);
    assert_eq!(k.first().unwrap(), "compaction_update", "{tail:#?}");
    assert_eq!(k.last().unwrap(), "compaction_update", "{tail:#?}");
    assert!(
        k[1..k.len() - 1].iter().all(|x| x == "usage_update"),
        "{k:?}"
    );
    assert!(k.len() >= 3, "{k:?}");
    let (start, usage, done) = (&tail[0], &tail[tail.len() - 2], &tail[tail.len() - 1]);
    assert_eq!(start["status"], "in_progress");
    assert_eq!(start["_meta"]["sandcrab"]["reason"], "manual");
    assert_eq!(done["status"], "completed");
    assert_eq!(done["compactionId"], start["compactionId"]);
    let id = start["compactionId"].as_str().unwrap();
    assert!(
        id.len() == 36
            && id.starts_with("cmp_")
            && id[4..]
                .chars()
                .all(|c| c.is_ascii_hexdigit() && !c.is_uppercase()),
        "{id}"
    );
    let meta = &done["_meta"]["sandcrab"];
    assert_eq!(meta["reason"], "manual");
    assert!(["stubbed", "summary", "dropped"].contains(&meta["method"].as_str().unwrap()));
    let (tb, ta) = (
        meta["tokensBefore"].as_u64().unwrap(),
        meta["tokensAfter"].as_u64().unwrap(),
    );
    // The scripted model reports tiny usage, so only that both are counted is checked.
    assert!(tb > 0 && ta > 0, "{meta}");
    assert_eq!(usage["used"].as_u64().unwrap(), ta);
    assert!(usage.get("_meta").is_none(), "{usage}");
    assert_eq!(compaction_updates(&a).len(), 2);
    assert_eq!(a.finish().0, 0);
}

/// Without the capability: today's `usage_update` with `_meta.sandcrab.compaction` only.
#[test]
fn compact_without_the_capability_sends_the_legacy_usage_update_only() {
    let dirs = Dirs::new();
    let (mut a, model, sid) = a_long_conversation(&dirs, json!({}), 5);
    let before = model.bodies().len();
    let r = prompt_text_of(&mut a, &sid, "/compact");
    assert_eq!(r["result"]["stopReason"], "end_turn", "{r}");
    assert_eq!(model.bodies().len(), before + 1);
    assert!(compaction_updates(&a).is_empty());
    let legacy = a
        .updates()
        .into_iter()
        .rfind(|u| u["sessionUpdate"] == "usage_update")
        .unwrap();
    let c = &legacy["_meta"]["sandcrab"]["compaction"];
    assert_eq!(c["reason"], "manual", "{legacy}");
    for k in [
        "method",
        "messagesBefore",
        "messagesAfter",
        "tokensBefore",
        "tokensAfter",
    ] {
        assert!(c.get(k).is_some(), "{k}: {legacy}");
    }
    assert_eq!(legacy["used"], c["tokensAfter"]);
    assert_eq!(a.finish().0, 0);
}

/// With the capability and a conversation too short: `in_progress`, `failed` with
/// `nothingToCompact`, one message, `end_turn`, no model request.
#[test]
fn compact_with_nothing_to_compact_and_the_capability_fails_the_compaction_not_the_prompt() {
    let dirs = Dirs::new();
    let model = Model::start(vec![]);
    let mut a = Agent::spawn(&dirs, Some(&model.url), Some("k"), &[]);
    a.initialize();
    let sid = a.new_session(&dirs);
    let r = prompt_text_of(&mut a, &sid, "/compact");
    assert_eq!(r["result"]["stopReason"], "end_turn", "{r}");
    assert!(r.get("error").is_none());
    let ups = a.updates();
    let from = ups
        .iter()
        .position(|u| u["sessionUpdate"] == "compaction_update")
        .unwrap();
    assert_eq!(
        kinds(&ups[from..]),
        [
            "compaction_update",
            "compaction_update",
            "agent_message_chunk"
        ],
        "{ups:#?}"
    );
    assert_eq!(ups[from]["status"], "in_progress");
    let failed = &ups[from + 1];
    assert_eq!(failed["status"], "failed");
    assert_eq!(failed["compactionId"], ups[from]["compactionId"]);
    assert_eq!(failed["_meta"]["sandcrab"]["nothingToCompact"], true);
    assert!(
        failed["error"]
            .as_str()
            .unwrap()
            .starts_with("nothing to compact")
    );
    assert!(model.bodies().is_empty());
    assert_eq!(a.finish().0, 0);
}

/// `session/cancel` while `/compact` waits for the summary: the prompt is answered
/// `cancelled`, the entity ends `cancelled` with the engine's message, no meter moves, and
/// the session takes the next prompt.
#[test]
fn compact_cancelled_while_it_runs_ends_cancelled_and_the_session_goes_on() {
    for caps in [json!({"session":{"compaction":{}}}), json!({})] {
        let dirs = Dirs::new();
        let (mut a, model, sid) = a_long_conversation_then(&dirs, caps.clone(), 3, Step::Stall);
        let before = model.bodies().len();
        let usage_before = kinds(&a.updates())
            .iter()
            .filter(|k| *k == "usage_update")
            .count();
        let p = a.request(
            "session/prompt",
            json!({"sessionId": sid, "prompt": [{"type": "text", "text": "/compact"}]}),
        );
        // The summary request is under way.
        let t = Instant::now();
        while model.bodies().len() == before {
            assert!(t.elapsed() < Duration::from_secs(10), "no summary request");
            std::thread::sleep(Duration::from_millis(20));
        }
        a.notify("session/cancel", json!({"sessionId": sid}));
        let r = a.response(p);
        assert_eq!(r["result"]["stopReason"], "cancelled", "{caps}: {r}");
        let cu = compaction_updates(&a);
        if caps["session"]["compaction"].is_object() {
            assert_eq!(cu.len(), 2, "{cu:#?}");
            assert_eq!(cu[0]["status"], "in_progress");
            assert_eq!(cu[1]["status"], "cancelled");
            assert_eq!(cu[1]["compactionId"], cu[0]["compactionId"]);
            assert!(
                cu[1]["error"]
                    .as_str()
                    .unwrap()
                    .starts_with("compaction cancelled")
            );
        } else {
            assert!(cu.is_empty(), "{cu:#?}");
        }
        // Nothing changed: no meter, no note.
        let ups = a.updates();
        assert_eq!(
            kinds(&ups).iter().filter(|k| *k == "usage_update").count(),
            usage_before,
            "{ups:#?}"
        );
        // Not stuck: the next prompt is an ordinary turn (the script is over: an error).
        let r = prompt_text_of(&mut a, &sid, "next");
        assert!(r.get("result").is_some() || r.get("error").is_some(), "{r}");
        assert!(
            r["error"]["message"]
                .as_str()
                .is_none_or(|m| !m.contains("already running")),
            "{r}"
        );
        assert_eq!(a.finish().0, 0);
    }
}

/// The model fails the summary request: the prompt is still answered `end_turn`, never a
/// hang, and the one entity ends once, with the same id (the engine falls back to dropping
/// old rounds, or reports the failure).
#[test]
fn compact_when_the_model_fails_the_summary_still_answers_the_prompt() {
    let dirs = Dirs::new();
    let (mut a, model, sid) = a_long_conversation_then(
        &dirs,
        json!({"session":{"compaction":{}}}),
        5,
        Step::Status(400, "invalid_request_error"),
    );
    let before = model.bodies().len();
    let r = prompt_text_of(&mut a, &sid, "/compact");
    assert_eq!(r["result"]["stopReason"], "end_turn", "{r}");
    assert_eq!(
        model.bodies().len(),
        before + 1,
        "one summary request, no turn"
    );
    let cu = compaction_updates(&a);
    assert_eq!(cu.len(), 2, "{cu:#?}");
    assert_eq!(cu[0]["status"], "in_progress");
    assert_eq!(cu[1]["compactionId"], cu[0]["compactionId"]);
    match cu[1]["status"].as_str().unwrap() {
        "completed" => assert_eq!(cu[1]["_meta"]["sandcrab"]["method"], "dropped", "{cu:#?}"),
        "failed" => {
            assert!(
                cu[1]["error"]
                    .as_str()
                    .unwrap()
                    .starts_with("compaction failed")
            );
            assert!(cu[1]["_meta"]["sandcrab"].get("nothingToCompact").is_none());
        }
        s => panic!("{s}: {cu:#?}"),
    }
    assert_eq!(a.finish().0, 0);
}
