//! `sandcrab-agent acp --host-sandbox` as a host program sees it: the built binary on pipes, a
//! loopback model, and tools that run in the agent's own process on real files and real
//! processes. No sandbox, no Docker, no `/dev/kvm`, no `crabd`.
#![cfg(all(unix, feature = "host-sandbox"))]

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

const WAIT: Duration = Duration::from_secs(20);
const NOTICE: &str =
    "sandcrab-agent: host-sandbox mode (tools run in this process; caller owns isolation)";

// ---------------------------------------------------------------- loopback model

fn read_request(stream: &mut TcpStream) -> Option<Vec<u8>> {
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
    Some(body)
}

fn text(t: &str) -> Value {
    json!({"type": "text", "text": t})
}

fn tool_use(id: &str, name: &str, input: Value) -> Value {
    json!({"type": "tool_use", "id": id, "name": name, "input": input})
}

fn event(v: &Value) -> String {
    format!("event: {}\ndata: {v}\n\n", v["type"].as_str().unwrap())
}

fn sse(blocks: &[Value], stop: &str) -> String {
    let mut s = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"m\",\"model\":\"claude-sonnet-5-5\",\"usage\":{\"input_tokens\":10,\"output_tokens\":1}}}\n\n".to_owned();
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

/// One scripted model message per request, in order; records the request bodies.
struct Model {
    url: String,
    bodies: Arc<Mutex<Vec<Value>>>,
}

impl Model {
    fn start(replies: Vec<(Vec<Value>, &'static str)>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let bodies: Arc<Mutex<Vec<Value>>> = Arc::default();
        let seen = bodies.clone();
        let replies = Arc::new(Mutex::new(VecDeque::from(replies)));
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                let (replies, seen) = (replies.clone(), seen.clone());
                std::thread::spawn(move || {
                    let Some(body) = read_request(&mut stream) else {
                        return;
                    };
                    seen.lock()
                        .unwrap()
                        .push(serde_json::from_slice(&body).unwrap_or(Value::Null));
                    let reply = replies.lock().unwrap().pop_front();
                    let out = match reply {
                        Some((blocks, stop)) => format!(
                            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\
                             connection: close\r\n\r\n{}",
                            sse(&blocks, stop)
                        ),
                        None => {
                            let body = "{\"type\":\"error\",\"error\":{\"type\":\
                                        \"invalid_request_error\",\"message\":\"the script is over\"}}";
                            format!(
                                "HTTP/1.1 400 Bad Request\r\ncontent-type: application/json\r\n\
                                 content-length: {}\r\nconnection: close\r\n\r\n{body}",
                                body.len()
                            )
                        }
                    };
                    let _ = stream.write_all(out.as_bytes());
                    let _ = stream.flush();
                });
            }
        });
        Self { url, bodies }
    }

    fn bodies(&self) -> Vec<Value> {
        self.bodies.lock().unwrap().clone()
    }

    /// The content of the `tool_result` block the model was sent for a tool use id.
    fn tool_result(&self, id: &str) -> String {
        for body in self.bodies() {
            for m in body["messages"].as_array().into_iter().flatten() {
                for block in m["content"].as_array().into_iter().flatten() {
                    if block["type"] == "tool_result" && block["tool_use_id"] == id {
                        let c = &block["content"];
                        return c.as_str().map_or_else(|| c.to_string(), str::to_owned);
                    }
                }
            }
        }
        panic!("no tool result for {id}");
    }
}

// ---------------------------------------------------------------- the agent process

struct Dirs {
    _tmp: tempfile::TempDir,
    root: PathBuf,
}

impl Dirs {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        for d in ["work", "extra", "state"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        Self { _tmp: tmp, root }
    }

    fn path(&self, name: &str) -> String {
        self.root.join(name).display().to_string()
    }

    fn file(&self, name: &str) -> PathBuf {
        self.root.join(name)
    }
}

struct Agent {
    child: Child,
    stdin: Option<ChildStdin>,
    rx: Receiver<Value>,
    stderr: Arc<Mutex<String>>,
    seen: Vec<Value>,
    next_id: u64,
}

impl Agent {
    /// `sandcrab-agent <args>` with exactly `env` (plus the state root), nothing inherited but
    /// `PATH`: no `SANDCRAB_CRABD`, no Docker socket, no backend.
    fn spawn(dirs: &Dirs, env: &[(&str, &str)], args: &[&str]) -> Self {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_sandcrab-agent"));
        cmd.env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("SANDCRAB_HOME", dirs.root.join("state"))
            .env("RUST_LOG", "debug")
            .envs(env.iter().copied())
            .current_dir(dirs.root.join("work"))
            .args(args)
            .stdin(Stdio::piped())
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
        std::thread::spawn(move || {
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
            seen: Vec::new(),
            next_id: 0,
        }
    }

    /// `sandcrab-agent acp --host-sandbox` on the loopback model, key `k`.
    fn host(dirs: &Dirs, model: &Model, extra_env: &[(&str, &str)], args: &[&str]) -> Self {
        let mut env = vec![
            ("ANTHROPIC_BASE_URL", model.url.as_str()),
            ("ANTHROPIC_API_KEY", "k"),
        ];
        env.extend_from_slice(extra_env);
        let mut argv = vec!["acp", "--host-sandbox"];
        argv.extend_from_slice(args);
        Self::spawn(dirs, &env, &argv)
    }

    fn stderr(&self) -> String {
        self.stderr.lock().unwrap().clone()
    }

    fn send(&mut self, v: &Value) {
        let stdin = self.stdin.as_mut().unwrap();
        stdin.write_all(v.to_string().as_bytes()).unwrap();
        stdin.write_all(b"\n").unwrap();
        stdin.flush().unwrap();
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

    fn until(&mut self, what: &str, pred: impl Fn(&Value) -> bool) -> Value {
        let deadline = Instant::now() + WAIT;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let Ok(v) = self.rx.recv_timeout(left) else {
                panic!(
                    "no {what} in time\nseen: {:#?}\nstderr: {}",
                    self.seen,
                    self.stderr()
                );
            };
            assert_eq!(v["jsonrpc"], "2.0", "not a protocol message: {v}");
            self.seen.push(v.clone());
            if pred(&v) {
                return v;
            }
        }
    }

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
                "clientCapabilities": {"fs": {"readTextFile": false, "writeTextFile": false}, "terminal": false},
                "clientInfo": {"name": "test-host", "version": "0"},
            }),
        )
    }

    fn new_session(&mut self, params: Value) -> String {
        self.ok("session/new", params)["sessionId"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    fn prompt(&mut self, sid: &str, t: &str) -> Value {
        self.call(
            "session/prompt",
            json!({"sessionId": sid, "prompt": [{"type": "text", "text": t}]}),
        )
    }

    /// Close stdin and wait for the process to end: exit code and stderr.
    fn finish(mut self) -> (i32, String) {
        drop(self.stdin.take());
        let code = self.wait_exit();
        // The stderr reader may lag the exit by a moment.
        std::thread::sleep(Duration::from_millis(100));
        (code, self.stderr())
    }

    fn wait_exit(&mut self) -> i32 {
        let deadline = Instant::now() + WAIT;
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status.code().unwrap_or(-1);
            }
            assert!(Instant::now() < deadline, "the agent did not exit");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Agent {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// True once `pid` is gone or a zombie. `ps`, not `/proc`: macOS too. Without `ps` the
/// process reads as running, so a test that needs this fails instead of passing.
fn pid_dead(pid: u32) -> bool {
    let Ok(o) = Command::new("ps")
        .args(["-o", "stat=", "-p", &pid.to_string()])
        .output()
    else {
        return false;
    };
    let stat = String::from_utf8_lossy(&o.stdout);
    !o.status.success() || stat.trim().is_empty() || stat.trim().starts_with('Z')
}

fn wait_dead(pid: u32) -> bool {
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if pid_dead(pid) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    false
}

fn wait_file(path: &Path) -> String {
    let deadline = Instant::now() + WAIT;
    loop {
        if let Ok(s) = std::fs::read_to_string(path)
            && s.ends_with('\n')
        {
            return s;
        }
        assert!(
            Instant::now() < deadline,
            "{} never written",
            path.display()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn session_in(dirs: &Dirs) -> Value {
    json!({"cwd": dirs.path("work"), "mcpServers": []})
}

// ---------------------------------------------------------------- start and refusals

#[test]
fn it_starts_without_a_backend_and_says_so_on_every_start() {
    let dirs = Dirs::new();
    let model = Model::start(vec![]);
    for _ in 0..2 {
        // No backend, no template, no crabd, no Docker socket: nothing of a sandbox.
        let mut a = Agent::host(&dirs, &model, &[], &[]);
        a.initialize();
        let (code, stderr) = a.finish();
        assert_eq!(code, 0, "{stderr}");
        assert_eq!(stderr.matches(NOTICE).count(), 1, "{stderr}");
    }
    // Without the flag, the ordinary ACP mode still wants a backend: never a fallback.
    let mut a = Agent::spawn(&dirs, &[("ANTHROPIC_API_KEY", "k")], &["acp"]);
    let code = a.wait_exit();
    std::thread::sleep(Duration::from_millis(100));
    let stderr = a.stderr();
    assert_ne!(code, 0);
    assert!(stderr.contains("no backend selected"), "{stderr}");
    assert!(!stderr.contains(NOTICE), "{stderr}");
}

fn refused(dirs: &Dirs, env: &[(&str, &str)], args: &[&str], needle: &str) {
    let mut a = Agent::spawn(dirs, env, args);
    let code = a.wait_exit();
    std::thread::sleep(Duration::from_millis(100));
    let stderr = a.stderr();
    assert_ne!(code, 0, "{args:?} started: {stderr}");
    assert!(
        stderr.contains("--host-sandbox cannot be combined with") && stderr.contains(needle),
        "{args:?}: {stderr}"
    );
    assert!(!stderr.contains(NOTICE), "{args:?}: {stderr}");
}

#[test]
fn it_is_refused_with_a_backend_or_the_fake_executor() {
    let dirs = Dirs::new();
    let key = [("ANTHROPIC_API_KEY", "k")];
    refused(
        &dirs,
        &key,
        &["acp", "--host-sandbox", "--fake-executor"],
        "--fake-executor",
    );
    refused(
        &dirs,
        &key,
        &["--network", "disabled", "acp", "--host-sandbox"],
        "--network",
    );
    refused(
        &dirs,
        &key,
        &["--template", "base", "acp", "--host-sandbox"],
        "--template",
    );
    #[cfg(feature = "docker")]
    {
        refused(
            &dirs,
            &key,
            &["--backend", "docker", "acp", "--host-sandbox"],
            "--backend docker",
        );
        refused(
            &dirs,
            &[("ANTHROPIC_API_KEY", "k"), ("SANDCRAB_BACKEND", "docker")],
            &["acp", "--host-sandbox"],
            "SANDCRAB_BACKEND",
        );
    }
}

#[test]
fn the_interactive_command_line_does_not_know_the_flag() {
    let dirs = Dirs::new();
    for args in [&["--host-sandbox"][..], &["--host-sandbox", "-p", "hi"]] {
        let mut a = Agent::spawn(&dirs, &[("ANTHROPIC_API_KEY", "k")], args);
        let code = a.wait_exit();
        std::thread::sleep(Duration::from_millis(100));
        let stderr = a.stderr();
        assert_eq!(code, 2, "{stderr}");
        assert!(
            stderr.contains("unexpected argument '--host-sandbox'"),
            "{stderr}"
        );
    }
}

// ---------------------------------------------------------------- sessions

#[test]
fn tools_run_here_and_ask_mode_asks_before_changes() {
    let dirs = Dirs::new();
    let model = Model::start(vec![
        (
            vec![tool_use(
                "w1",
                "file_write",
                json!({"path": "notes.md", "content": "hi\n"}),
            )],
            "tool_use",
        ),
        (
            vec![tool_use(
                "e1",
                "file_edit",
                json!({"path": "notes.md", "old_string": "hi", "new_string": "bye"}),
            )],
            "tool_use",
        ),
        (
            vec![tool_use("r1", "file_read", json!({"path": "notes.md"}))],
            "tool_use",
        ),
        (
            vec![tool_use(
                "b1",
                "bash",
                json!({"command": "cat notes.md; echo ran > ran.txt; pwd"}),
            )],
            "tool_use",
        ),
        (
            vec![tool_use(
                "b2",
                "bash",
                json!({"command": "touch refused.txt"}),
            )],
            "tool_use",
        ),
        (vec![text("Done.")], "end_turn"),
        (vec![text("Again.")], "end_turn"),
    ]);
    let mut a = Agent::host(&dirs, &model, &[], &["--host-owned", "approvals"]);
    let init = a.initialize();
    assert_eq!(init["agentCapabilities"]["loadSession"], true, "{init}");
    let new = a.ok("session/new", session_in(&dirs));
    let sid = new["sessionId"].as_str().unwrap().to_owned();
    assert_eq!(new["modes"]["currentModeId"], "ask");
    let prompt = a.request(
        "session/prompt",
        json!({"sessionId": sid, "prompt": [{"type": "text", "text": "go"}]}),
    );
    let mut asked = Vec::new();
    let answer = loop {
        let m = a.until("permission request or result", |v| {
            v["method"] == "session/request_permission" || v["id"] == prompt
        });
        if m.get("method").is_none() {
            break m;
        }
        let call = m["params"]["toolCall"]["toolCallId"]
            .as_str()
            .unwrap()
            .to_owned();
        let option = if matches!(call.as_str(), "w1" | "b1") {
            "allow_once"
        } else {
            "reject_once"
        };
        a.send(&json!({"jsonrpc": "2.0", "id": m["id"], "result": {"outcome": {"outcome": "selected", "optionId": option}}}));
        asked.push(call);
    };
    assert_eq!(answer["result"]["stopReason"], "end_turn", "{answer}");
    // The read was never asked about; every change was.
    assert_eq!(asked, ["w1", "e1", "b1", "b2"]);
    // Allowed calls changed the real directory; refused ones did not.
    assert_eq!(
        std::fs::read_to_string(dirs.file("work/notes.md")).unwrap(),
        "hi\n"
    );
    assert_eq!(
        std::fs::read_to_string(dirs.file("work/ran.txt")).unwrap(),
        "ran\n"
    );
    assert!(!dirs.file("work/refused.txt").exists());
    assert!(
        model.tool_result("r1").contains("hi"),
        "{}",
        model.tool_result("r1")
    );
    let b1 = model.tool_result("b1");
    assert!(
        b1.contains("hi\\n") && b1.contains(&dirs.path("work")),
        "{b1}"
    );
    assert!(model.tool_result("e1").contains("permission_denied"));
    // The system prompt tells the model where its tools run.
    a.ok("session/set_mode", json!({"sessionId":sid,"modeId":"auto"}));
    a.ok(
        "session/prompt",
        json!({"sessionId":sid,"prompt":[{"type":"text","text":"again"}]}),
    );
    let bodies = model.bodies();
    assert_eq!(
        bodies.first().unwrap()["system"],
        bodies.last().unwrap()["system"]
    );
    let system = bodies[0]["system"].to_string();
    assert!(system.contains("# Approvals"));
    assert!(system.contains("caller"), "{system}");
    assert!(!system.contains("Sandcrab template"), "{system}");
    assert!(!system.contains("--template render"), "{system}");
    let (code, stderr) = a.finish();
    assert_eq!(code, 0, "{stderr}");
}

#[test]
fn read_only_directories_and_allowed_roots_are_enforced() {
    let dirs = Dirs::new();
    std::fs::write(dirs.file("extra/keep.txt"), "kept\n").unwrap();
    std::fs::write(dirs.file("work/a.txt"), "a\n").unwrap();
    std::os::unix::fs::symlink(dirs.file("extra"), dirs.file("work/ro-link")).unwrap();
    let extra = dirs.path("extra");
    let calls = [
        (
            "c1",
            "file_write",
            json!({"path": format!("{extra}/new.txt"), "content": "x"}),
        ),
        (
            "c2",
            "file_write",
            json!({"path": "ro-link/via-link.txt", "content": "x"}),
        ),
        (
            "c3",
            "file_edit",
            json!({"path": format!("{extra}/keep.txt"), "old_string": "kept", "new_string": "gone"}),
        ),
        (
            "c4",
            "file_delete",
            json!({"path": format!("{extra}/keep.txt")}),
        ),
        (
            "c5",
            "file_move",
            json!({"from": "a.txt", "to": format!("{extra}/a.txt")}),
        ),
        (
            "c6",
            "file_move",
            json!({"from": format!("{extra}/keep.txt"), "to": "moved.txt"}),
        ),
        (
            "c7",
            "upload",
            json!({"path": format!("{extra}/up.bin"), "content_base64": "eA=="}),
        ),
        (
            "c8",
            "file_read",
            json!({"path": format!("{extra}/keep.txt")}),
        ),
        (
            "c9",
            "file_write",
            json!({"path": "ok.txt", "content": "ok\n"}),
        ),
    ];
    let mut replies: Vec<(Vec<Value>, &'static str)> = calls
        .iter()
        .map(|(id, name, input)| (vec![tool_use(id, name, input.clone())], "tool_use"))
        .collect();
    replies.push((vec![text("Done.")], "end_turn"));
    let model = Model::start(replies);
    let mut a = Agent::host(&dirs, &model, &[], &["--mode", "auto"]);
    a.initialize();
    let sid = a.new_session(json!({
        "cwd": dirs.path("work"),
        "additionalDirectories": [extra],
        "mcpServers": [],
        "_meta": {"sandcrab": {"readOnlyDirectories": [extra]}},
    }));
    let r = a.prompt(&sid, "go");
    assert_eq!(r["result"]["stopReason"], "end_turn", "{r}");
    for id in ["c1", "c2", "c3", "c4", "c5", "c6", "c7"] {
        let res = model.tool_result(id);
        assert!(res.contains("path_not_allowed"), "{id}: {res}");
    }
    assert!(model.tool_result("c8").contains("kept"));
    assert!(!model.tool_result("c9").contains("error"));
    // Nothing in the read-only directory changed.
    let mut names: Vec<String> = std::fs::read_dir(dirs.file("extra"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    assert_eq!(names, ["keep.txt"]);
    assert_eq!(
        std::fs::read_to_string(dirs.file("extra/keep.txt")).unwrap(),
        "kept\n"
    );
    assert!(dirs.file("work/a.txt").exists());
    assert_eq!(
        std::fs::read_to_string(dirs.file("work/ok.txt")).unwrap(),
        "ok\n"
    );
    let (code, stderr) = a.finish();
    assert_eq!(code, 0, "{stderr}");

    // The operator's bound on directories holds in this mode too.
    let mut a = Agent::host(
        &dirs,
        &model,
        &[("SANDCRAB_AGENT_ALLOWED_ROOTS", extra.as_str())],
        &[],
    );
    a.initialize();
    let r = a.call("session/new", session_in(&dirs));
    assert_eq!(r["error"]["data"]["kind"], "directory_not_allowed", "{r}");
    assert_eq!(a.finish().0, 0);
}

#[test]
fn cancel_stops_the_command_and_its_process_group() {
    let dirs = Dirs::new();
    let model = Model::start(vec![
        (
            vec![tool_use(
                "b1",
                "bash",
                json!({"command": "sleep 300 & echo $! > sleeper.pid; wait"}),
            )],
            "tool_use",
        ),
        (vec![text("Next.")], "end_turn"),
    ]);
    let mut a = Agent::host(&dirs, &model, &[], &["--mode", "auto"]);
    a.initialize();
    let sid = a.new_session(session_in(&dirs));
    let p = a.request(
        "session/prompt",
        json!({"sessionId": sid, "prompt": [{"type": "text", "text": "sleep"}]}),
    );
    let pid: u32 = wait_file(&dirs.file("work/sleeper.pid"))
        .trim()
        .parse()
        .unwrap();
    assert!(!pid_dead(pid));
    let t = Instant::now();
    a.notify("session/cancel", json!({"sessionId": sid}));
    let r = a.response(p);
    assert_eq!(r["result"]["stopReason"], "cancelled", "{r}");
    assert!(t.elapsed() < Duration::from_secs(5), "{:?}", t.elapsed());
    assert!(
        wait_dead(pid),
        "the command's process group outlived the cancel"
    );
    // The session goes on.
    let r = a.prompt(&sid, "again");
    assert_eq!(r["result"]["stopReason"], "end_turn", "{r}");
    assert_eq!(a.finish().0, 0);
}

#[test]
fn background_processes_end_with_the_process() {
    let dirs = Dirs::new();
    let model = Model::start(vec![
        (
            vec![tool_use(
                "s1",
                "process_start",
                json!({"command": "sleep 300"}),
            )],
            "tool_use",
        ),
        (vec![text("Started.")], "end_turn"),
    ]);
    let mut a = Agent::host(&dirs, &model, &[], &["--mode", "auto"]);
    a.initialize();
    let sid = a.new_session(session_in(&dirs));
    let r = a.prompt(&sid, "start it");
    assert_eq!(r["result"]["stopReason"], "end_turn", "{r}");
    let started = model.tool_result("s1");
    let pid: u32 = started
        .split("\"pid\":")
        .nth(1)
        .and_then(|rest| rest.split(|c: char| !c.is_ascii_digit()).next())
        .and_then(|n| n.parse().ok())
        .unwrap_or_else(|| panic!("no pid in {started}"));
    assert!(!pid_dead(pid));
    // End of stdin: the session closes, and with it everything it started.
    let (code, stderr) = a.finish();
    assert_eq!(code, 0, "{stderr}");
    assert!(wait_dead(pid), "a process_start program outlived the agent");
}

#[test]
fn a_session_is_resumed_by_a_new_process() {
    let dirs = Dirs::new();
    let model = Model::start(vec![
        (
            vec![tool_use(
                "w1",
                "file_write",
                json!({"path": "a.txt", "content": "1\n"}),
            )],
            "tool_use",
        ),
        (vec![text("The answer is 42.")], "end_turn"),
    ]);
    let mut a = Agent::host(&dirs, &model, &[], &["--mode", "auto"]);
    a.initialize();
    let sid = a.new_session(session_in(&dirs));
    let r = a.prompt(&sid, "What is the answer?");
    assert_eq!(r["result"]["stopReason"], "end_turn", "{r}");
    assert_eq!(a.finish().0, 0);

    let model = Model::start(vec![(vec![text("Still 42.")], "end_turn")]);
    let mut a = Agent::host(&dirs, &model, &[], &["--mode", "auto"]);
    a.initialize();
    a.ok(
        "session/resume",
        json!({"sessionId": sid, "cwd": dirs.path("work"), "mcpServers": []}),
    );
    let r = a.prompt(&sid, "And now?");
    assert_eq!(r["result"]["stopReason"], "end_turn", "{r}");
    let sent = model.bodies()[0]["messages"].to_string();
    assert!(
        sent.contains("What is the answer?")
            && sent.contains("The answer is 42.")
            && sent.contains("And now?"),
        "{sent}"
    );
    assert_eq!(a.finish().0, 0);
}

#[test]
fn model_keys_are_not_in_the_tools_environment() {
    keys_are_kept_from_tools(
        "SANDCRAB_AGENT_PROVIDER",
        "SANDCRAB_AGENT_API_KEY_ENV",
        false,
        false,
    );
}

/// The key variable named by the old spelling (`CRABAGENT_API_KEY_ENV`, kept during 0.4.x)
/// is kept from the tools just the same (#23).
#[test]
fn a_key_variable_named_by_the_old_spelling_is_not_in_the_tools_environment() {
    keys_are_kept_from_tools("CRABAGENT_PROVIDER", "CRABAGENT_API_KEY_ENV", false, false);
}

#[test]
fn host_declared_proxy_keys_reach_tools() {
    keys_are_kept_from_tools(
        "SANDCRAB_AGENT_PROVIDER",
        "SANDCRAB_AGENT_API_KEY_ENV",
        true,
        false,
    );
}

#[test]
fn subq_proxy_variable_is_stripped_when_it_holds_the_active_model_key() {
    keys_are_kept_from_tools(
        "SANDCRAB_AGENT_PROVIDER",
        "SANDCRAB_AGENT_API_KEY_ENV",
        true,
        true,
    );
}

/// Exercise the inherited environment of both `bash` and `process_start`.
fn keys_are_kept_from_tools(
    provider_var: &str,
    key_env_var: &str,
    declare_proxy: bool,
    use_subq_key: bool,
) {
    let dirs = Dirs::new();
    let model = Model::start(vec![
        (
            vec![tool_use("b1", "bash", json!({"command": "env"}))],
            "tool_use",
        ),
        (
            vec![tool_use(
                "s1",
                "process_start",
                json!({"command": "env > started-env.pipe"}),
            )],
            "tool_use",
        ),
        (
            vec![tool_use(
                "b2",
                "bash",
                json!({"command": "cat started-env.pipe"}),
            )],
            "tool_use",
        ),
        (vec![text("Done.")], "end_turn"),
    ]);
    assert!(
        Command::new("mkfifo")
            .arg(dirs.root.join("work/started-env.pipe"))
            .status()
            .unwrap()
            .success()
    );
    // The opt-in case also resolves the custom variable from its legacy spelling.
    let (model_key_var, inherited_key_var) = if declare_proxy {
        ("SANDCRAB_AGENT_GATEWAY_TOKEN", "CRABAGENT_GATEWAY_TOKEN")
    } else {
        ("GATEWAY_TOKEN", "GATEWAY_TOKEN")
    };
    let proxy_token = concat!(
        "polvo-cred-",
        "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
    );
    let subq_key = if use_subq_key {
        "gw-secret-5d1c"
    } else {
        concat!(
            "polvo-cred-",
            "abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789"
        )
    };
    let secrets = [
        (inherited_key_var, "gw-secret-5d1c"),
        ("ANTHROPIC_API_KEY", "sk-ant-secret-77ab"),
        ("OPENAI_API_KEY", proxy_token),
        ("OPENROUTER_API_KEY", "sk-or-secret-9a2b"),
        ("OPENCODE_API_KEY", "gw-secret-5d1c"),
        ("ARBITRARY_COPY", "gw-secret-5d1c"),
        ("SUBQ_API_KEY", subq_key),
    ];
    let mut env: Vec<(&str, &str)> = vec![
        ("ANTHROPIC_BASE_URL", model.url.as_str()),
        (provider_var, "anthropic"),
        (
            key_env_var,
            if use_subq_key {
                "SUBQ_API_KEY"
            } else {
                model_key_var
            },
        ),
        ("CANARY", "inherited-1"),
    ];
    if declare_proxy {
        env.push((
            "SANDCRAB_HOST_PROXY_KEY_VARS",
            "OPENAI_API_KEY, ANTHROPIC_API_KEY, SANDCRAB_AGENT_GATEWAY_TOKEN, OPENCODE_API_KEY, ARBITRARY_COPY, SUBQ_API_KEY",
        ));
    }
    env.extend_from_slice(&secrets);
    let mut a = Agent::spawn(&dirs, &env, &["acp", "--host-sandbox", "--mode", "auto"]);
    a.initialize();
    let sid = a.new_session(session_in(&dirs));
    let r = a.prompt(&sid, "env");
    assert_eq!(r["result"]["stopReason"], "end_turn", "{r}");
    for id in ["b1", "b2"] {
        let out = model.tool_result(id);
        assert!(out.contains("CANARY=inherited-1"), "{id}: {out}");
        for (name, value) in secrets {
            if declare_proxy
                && (name == "OPENAI_API_KEY" || (name == "SUBQ_API_KEY" && !use_subq_key))
            {
                assert!(
                    out.contains(&format!("{name}={value}")),
                    "{id}: declared proxy key {name} missing"
                );
                continue;
            }
            assert!(!out.contains(value), "{id}: {name} reached a tool: {out}");
            assert!(
                !out.contains(&format!("{name}=")),
                "{id}: {name} is set: {out}"
            );
        }
    }
    // Provider resolution succeeded and the model received both tool environments.
    assert_eq!(model.bodies().len(), 4);
    assert_eq!(a.finish().0, 0);
}

#[test]
fn initialize_combines_startup_isolation_with_client_features() {
    let dirs = Dirs::new();
    let mut agent = Agent::spawn(
        &dirs,
        &[("ANTHROPIC_API_KEY", "test-key")],
        &["acp", "--host-sandbox"],
    );
    let r=agent.ok("initialize",json!({"protocolVersion":1,"clientCapabilities":{"_meta":{"sandcrab":{"hostOwned":["browser","memory","delegation"]}}}}));
    assert_eq!(
        r["agentCapabilities"]["_meta"]["sandcrab"]["hostOwned"],
        json!(["isolation", "browser", "delegation", "memory"])
    );
    assert_eq!(agent.finish().0, 0);
}

#[test]
fn startup_sessions_skips_an_unusable_state_root() {
    let dirs = Dirs::new();
    let state = dirs.file("work/state-file");
    std::fs::write(&state, "file").unwrap();
    let mut agent = Agent::spawn(
        &dirs,
        &[
            ("ANTHROPIC_API_KEY", "k"),
            ("SANDCRAB_HOME", state.to_str().unwrap()),
        ],
        &["acp", "--host-sandbox", "--host-owned", "sessions"],
    );
    assert_eq!(
        agent.initialize()["agentCapabilities"]["loadSession"],
        false
    );
    assert_eq!(agent.finish().0, 0);
}

#[test]
fn only_the_host_sandbox_flag_can_enable_isolation() {
    let dirs = Dirs::new();
    for (env, args) in [
        (
            vec![("SANDCRAB_AGENT_HOST_OWNED", "isolation")],
            vec!["acp"],
        ),
        (vec![("CRABAGENT_HOST_OWNED", "isolation")], vec!["acp"]),
        (vec![], vec!["config", "set", "host-owned", "isolation"]),
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_sandcrab-agent"))
            .env_clear()
            .env("SANDCRAB_HOME", dirs.file("state"))
            .envs(env)
            .args(args)
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains("isolation is set only by"));
    }
}

// ---------------------------------------------------------------- skills (#38)

/// A skill root staged read-only gives the index in the first user message; the model reads
/// the body with `file_read` through the tools of this process; `$HOME` and the state root
/// are not looked at.
#[test]
fn a_staged_skill_is_listed_and_its_body_is_read_with_file_read() {
    let dirs = Dirs::new();
    let skill = dirs.file("extra/.agents/skills/deploy");
    std::fs::create_dir_all(&skill).unwrap();
    std::fs::write(
        skill.join("SKILL.md"),
        "---\nname: deploy\ndescription: Ship the app.\n---\n# Deploy\nRun `make ship`.\n",
    )
    .unwrap();
    // Skills where an ambient scan would find them.
    let home = dirs.file("home");
    for root in [
        home.join(".agents/skills/ambient"),
        dirs.file("state/agent/skills/ambient2"),
    ] {
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("SKILL.md"), "---\ndescription: Ambient.\n---\n").unwrap();
    }
    let path = format!("{}/SKILL.md", skill.display());
    let model = Model::start(vec![
        (
            vec![tool_use("r1", "file_read", json!({"path": path}))],
            "tool_use",
        ),
        (vec![text("Read it.")], "end_turn"),
    ]);
    let home_s = home.display().to_string();
    let mut a = Agent::host(
        &dirs,
        &model,
        &[("HOME", home_s.as_str())],
        &["--mode", "auto"],
    );
    a.initialize();
    let extra = dirs.path("extra");
    let sid = a.new_session(json!({
        "cwd": dirs.path("work"),
        "additionalDirectories": [extra],
        "mcpServers": [],
        "_meta": {"sandcrab": {"readOnlyDirectories": [extra]}},
    }));
    let r = a.prompt(&sid, "deploy it");
    assert_eq!(r["result"]["stopReason"], "end_turn", "{r}");
    let first = model.bodies()[0].clone();
    let user = first["messages"][0]["content"].to_string();
    assert!(
        user.contains("<available_skills>")
            && user.contains(&format!("- deploy ({path}): Ship the app.")),
        "{user}"
    );
    assert!(!user.contains("make ship"), "the body is not in the index");
    assert!(!first["system"].to_string().contains("available_skills"));
    assert!(!user.contains("Ambient"), "{user}");
    // The body arrives with the call.
    let body = model.tool_result("r1");
    assert!(body.contains("make ship"), "{body}");
    let (code, stderr) = a.finish();
    assert_eq!(code, 0, "{stderr}");
}
