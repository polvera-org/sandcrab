//! Regression tests for the findings of `docs/reviews/agent-harness-review.md` that are
//! closed at the edges of the harness (process life, HTTP clients, MCP, the session store,
//! ACP serving). One test per finding, named after it; each one fails on the code the
//! review read. The built binary on pipes, loopback HTTP servers, the scripted tool
//! executor (`--fake-executor`). No network, no API key, no sandbox.
#![cfg(unix)]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

const WAIT: Duration = Duration::from_secs(20);
const BIN: &str = env!("CARGO_BIN_EXE_sandcrab-agent");

// ---------------------------------------------------------------- loopback HTTP

/// One HTTP/1.1 request.
#[derive(Debug, Clone)]
struct Req {
    /// The request line (`POST /v1/messages HTTP/1.1`), as sent.
    line: String,
    /// The head, lower-cased.
    head: String,
    body: Vec<u8>,
}

impl Req {
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or(Value::Null)
    }
}

/// What a loopback server does with one request.
enum Reply {
    /// Status line (after `HTTP/1.1 `), extra header lines (each ending in `\r\n`), body.
    Full(String, String, String),
    /// A model stream that starts and never ends.
    Stall,
    /// Wait, then answer.
    After(Duration, Box<Reply>),
}

fn ok_json(v: &Value) -> Reply {
    Reply::Full(
        "200 OK".into(),
        "content-type: application/json\r\n".into(),
        v.to_string(),
    )
}

fn ok_sse(body: String) -> Reply {
    Reply::Full(
        "200 OK".into(),
        "content-type: text/event-stream\r\n".into(),
        body,
    )
}

fn read_request(stream: &mut TcpStream) -> Option<Req> {
    let mut buf = Vec::new();
    let mut byte = [0u8; 1];
    while !buf.ends_with(b"\r\n\r\n") {
        if stream.read(&mut byte).ok()? == 0 {
            return None;
        }
        buf.push(byte[0]);
    }
    let raw = String::from_utf8_lossy(&buf).into_owned();
    let head = raw.to_ascii_lowercase();
    let len = head
        .lines()
        .find_map(|l| l.strip_prefix("content-length:"))
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(0);
    let mut body = vec![0u8; len];
    stream.read_exact(&mut body).ok()?;
    Some(Req {
        line: raw.lines().next().unwrap_or("").to_owned(),
        head,
        body,
    })
}

fn write_reply(stream: &mut TcpStream, reply: Reply) {
    match reply {
        Reply::Full(status, headers, body) => {
            let _ = write!(
                stream,
                "HTTP/1.1 {status}\r\n{headers}content-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.flush();
        }
        Reply::Stall => {
            let _ = stream.write_all(
                b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n",
            );
            let _ = stream.write_all(MESSAGE_START.as_bytes());
            let _ = stream.flush();
            let mut sink = [0u8; 64];
            while matches!(stream.read(&mut sink), Ok(n) if n > 0) {}
        }
        Reply::After(wait, then) => {
            std::thread::sleep(wait);
            write_reply(stream, *then);
        }
    }
}

/// A loopback HTTP server. `handler` gets each request and how many came before it.
struct Server {
    /// `http://127.0.0.1:<port>`.
    url: String,
    seen: Arc<Mutex<Vec<Req>>>,
}

impl Server {
    fn start(handler: impl Fn(&Req, usize) -> Reply + Send + Sync + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let seen: Arc<Mutex<Vec<Req>>> = Arc::default();
        let (log, handler) = (seen.clone(), Arc::new(handler));
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                let (log, handler) = (log.clone(), handler.clone());
                std::thread::spawn(move || {
                    let Some(req) = read_request(&mut stream) else {
                        return;
                    };
                    let n = {
                        let mut log = log.lock().unwrap();
                        log.push(req.clone());
                        log.len() - 1
                    };
                    write_reply(&mut stream, handler(&req, n));
                });
            }
        });
        Self { url, seen }
    }

    fn requests(&self) -> Vec<Req> {
        self.seen.lock().unwrap().clone()
    }
}

fn event(v: &Value) -> String {
    format!("event: {}\ndata: {v}\n\n", v["type"].as_str().unwrap())
}

const MESSAGE_START: &str = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"m\",\"model\":\"claude-sonnet-5-5\",\"usage\":{\"input_tokens\":100,\"output_tokens\":1}}}\n\n";

/// An Anthropic Messages stream with these blocks (`text`, or `tool_use`).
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

fn done(text: &str) -> Reply {
    ok_sse(sse(&[json!({"type": "text", "text": text})], "end_turn"))
}

fn tool_use(id: &str, name: &str, input: &Value) -> Reply {
    ok_sse(sse(
        &[json!({"type": "tool_use", "id": id, "name": name, "input": input})],
        "tool_use",
    ))
}

/// An MCP server (streamable HTTP, JSON answers, one session) with these tools; `call`
/// answers `tools/call`. `initialize_after`: how long `initialize` takes.
fn mcp_server(
    tools: Value,
    initialize_after: Duration,
    call: impl Fn(&Value) -> Reply + Send + Sync + 'static,
) -> Server {
    Server::start(move |req, _| {
        let v = req.json();
        let answer = |result: Value| json!({"jsonrpc": "2.0", "id": v["id"], "result": result});
        match v["method"].as_str().unwrap_or("") {
            "initialize" => Reply::After(
                initialize_after,
                Box::new(Reply::Full(
                    "200 OK".into(),
                    "content-type: application/json\r\nmcp-session-id: s1\r\n".into(),
                    answer(json!({
                        "protocolVersion": "2025-06-18",
                        "capabilities": {"tools": {}},
                        "serverInfo": {"name": "app", "version": "1"},
                    }))
                    .to_string(),
                )),
            ),
            "tools/list" => ok_json(&answer(json!({"tools": tools}))),
            "tools/call" => call(&v),
            m if m.starts_with("notifications/") => {
                Reply::Full("202 Accepted".into(), String::new(), String::new())
            }
            _ => Reply::Full(
                "405 Method Not Allowed".into(),
                String::new(),
                String::new(),
            ),
        }
    })
}

fn mcp_entry(server: &Server) -> Value {
    json!({"type": "http", "name": "app", "url": format!("{}/mcp", server.url), "headers": []})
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
        for d in ["work", "other", "state"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        Self { _tmp: tmp, root }
    }

    fn path(&self, name: &str) -> String {
        self.root.join(name).display().to_string()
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

/// `sandcrab-agent acp --fake-executor` with exactly `env` (nothing inherited) and `args`.
fn acp_command(dirs: &Dirs, env: &[(&str, &str)], args: &[&str]) -> Command {
    let mut cmd = Command::new(BIN);
    cmd.env_clear()
        .env("SANDCRAB_HOME", dirs.root.join("state"))
        .envs(env.iter().copied())
        .current_dir(dirs.root.join("work"))
        .args(["acp", "--fake-executor"])
        .args(args);
    cmd
}

impl Agent {
    fn spawn(dirs: &Dirs, env: &[(&str, &str)], args: &[&str]) -> Self {
        let mut cmd = acp_command(dirs, env, args);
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

    /// With the Anthropic client pointed at `model`.
    fn with_model(dirs: &Dirs, model: &Server) -> Self {
        Self::spawn(
            dirs,
            &[
                ("ANTHROPIC_API_KEY", "k"),
                ("ANTHROPIC_BASE_URL", &model.url),
            ],
            &[],
        )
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

    fn until(&mut self, what: &str, pred: impl Fn(&Value) -> bool) -> Value {
        let deadline = Instant::now() + WAIT;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let Ok(v) = self.rx.recv_timeout(left) else {
                panic!(
                    "no {what} in time\nseen: {:#?}\nstderr: {}",
                    self.seen,
                    self.stderr.lock().unwrap()
                );
            };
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

    fn initialize(&mut self) {
        self.ok("initialize", json!({"protocolVersion": 1}));
    }

    fn new_session(&mut self, dirs: &Dirs, mcp: &[Value]) -> String {
        let r = self.ok(
            "session/new",
            json!({"cwd": dirs.path("work"), "mcpServers": mcp}),
        );
        r["sessionId"].as_str().unwrap().to_owned()
    }

    fn prompt(&mut self, session: &str, text: &str) -> u64 {
        self.request(
            "session/prompt",
            json!({"sessionId": session, "prompt": [{"type": "text", "text": text}]}),
        )
    }

    fn stderr(&self) -> String {
        self.stderr.lock().unwrap().clone()
    }
}

impl Drop for Agent {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Wait for `child` at most `bound`; its exit code, or `None` (and it is killed).
fn exit_within(child: &mut Child, bound: Duration) -> Option<i32> {
    let deadline = Instant::now() + bound;
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return Some(status.code().unwrap_or(-1));
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn signal(child: &Child, name: &str) {
    let sent = Command::new("kill")
        .args([&format!("-{name}"), &child.id().to_string()])
        .status()
        .unwrap();
    assert!(sent.success());
}

// ---------------------------------------------------------------- H2

/// A host that wrote requests, never read the answers, and closed stdin: the writer is
/// stuck in a full pipe. `lines` answers fill the pipe (64 KiB on Linux) and leave some
/// queued, few enough that every line is read and the end of stdin is seen.
fn flooded_and_closed() -> (Dirs, Child) {
    let dirs = Dirs::new();
    let mut cmd = acp_command(&dirs, &[], &[]);
    // stdout: a pipe that nobody reads. It stays open for the life of `child`.
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = cmd.spawn().unwrap();
    let mut stdin = child.stdin.take().unwrap();
    for _ in 0..900 {
        // Not JSON: each line is answered with a parse error of about 100 bytes.
        stdin
            .write_all(b"this is not a protocol message\n")
            .unwrap();
    }
    drop(stdin);
    (dirs, child)
}

/// H2: after the end of stdin a termination signal must still end the process, within the
/// bound, also while the writer is stuck. (Before: the handlers were installed, nothing
/// listened to them any more, and only SIGKILL ended the process.)
#[test]
fn h2_a_signal_after_the_end_of_stdin_ends_the_process_within_the_bound() {
    let (_dirs, mut child) = flooded_and_closed();
    std::thread::sleep(Duration::from_millis(400));
    assert!(
        child.try_wait().unwrap().is_none(),
        "still writing its last answers"
    );
    let t = Instant::now();
    signal(&child, "TERM");
    let code = exit_within(&mut child, Duration::from_secs(8));
    assert_eq!(code, Some(143), "after {:?}", t.elapsed());
}

/// H2: and without a signal the end of stdin ends the process by itself, within the same
/// bound, with a client that never reads stdout.
#[test]
fn h2_the_end_of_stdin_ends_the_process_even_if_stdout_is_never_read() {
    let (_dirs, mut child) = flooded_and_closed();
    let t = Instant::now();
    let code = exit_within(&mut child, Duration::from_secs(8));
    assert_eq!(code, Some(0), "after {:?}", t.elapsed());
}

// ---------------------------------------------------------------- M3, L2, L7

/// M3: a redirect from the model endpoint is an error, not a second request that carries
/// the key and the conversation to another host.
#[test]
fn m3_a_redirect_from_the_model_endpoint_is_not_followed() {
    let elsewhere = Server::start(|_, _| done("from elsewhere"));
    let target = format!("{}/v1/messages", elsewhere.url);
    let model = Server::start(move |_, _| {
        Reply::Full(
            "307 Temporary Redirect".into(),
            format!("location: {target}\r\n"),
            String::new(),
        )
    });
    let dirs = Dirs::new();
    let mut a = Agent::with_model(&dirs, &model);
    a.initialize();
    let sid = a.new_session(&dirs, &[]);
    let id = a.prompt(&sid, "hi");
    let r = a.response(id);
    assert!(
        r["error"].is_object(),
        "a redirect is a failed request: {r}"
    );
    assert_eq!(model.requests().len(), 1);
    let leaked = elsewhere.requests();
    assert!(
        leaked.is_empty(),
        "the request went on to another host, x-api-key: {}",
        leaked[0].head.contains("x-api-key: k")
    );
}

/// L2: `Retry-After: NaN` is not a delay; the request is retried with the usual backoff
/// instead of ending in a panic of the request task.
#[test]
fn l2_a_retry_after_that_is_not_a_number_of_seconds_does_not_end_the_turn() {
    let model = Server::start(|_, n| {
        if n == 0 {
            Reply::Full(
                "429 Too Many Requests".into(),
                "content-type: application/json\r\nretry-after: NaN\r\n".into(),
                json!({"type": "error", "error": {"type": "rate_limit_error", "message": "slow down"}})
                    .to_string(),
            )
        } else {
            done("there")
        }
    });
    let dirs = Dirs::new();
    let mut a = Agent::with_model(&dirs, &model);
    a.initialize();
    let sid = a.new_session(&dirs, &[]);
    let id = a.prompt(&sid, "hi");
    let r = a.response(id);
    assert_eq!(r["result"]["stopReason"], "end_turn", "{r}\n{}", a.stderr());
    assert!(!a.stderr().contains("panicked"), "{}", a.stderr());
}

/// L7: an error text of the Anthropic endpoint (a gateway that echoes the key) reaches
/// neither the client nor stderr with the key in it, and is cut.
#[test]
fn l7_an_anthropic_error_that_echoes_the_key_is_redacted_and_cut() {
    const KEY: &str = "sk-test-0123456789abcdef";
    let model = Server::start(|_, _| {
        Reply::Full(
            "400 Bad Request".into(),
            "content-type: application/json\r\n".into(),
            json!({"type": "error", "error": {
                "type": "invalid_request_error",
                "message": format!("bad header x-api-key={KEY} {}", "x".repeat(100_000)),
            }})
            .to_string(),
        )
    });
    let dirs = Dirs::new();
    let mut a = Agent::spawn(
        &dirs,
        &[
            ("ANTHROPIC_API_KEY", KEY),
            ("ANTHROPIC_BASE_URL", &model.url),
            ("RUST_LOG", "debug"),
        ],
        &[],
    );
    a.initialize();
    let sid = a.new_session(&dirs, &[]);
    let id = a.prompt(&sid, "hi");
    let r = a.response(id);
    let message = r["error"]["message"].as_str().unwrap_or("");
    assert!(
        !r.to_string().contains(KEY),
        "the key is in the answer: {message:.200}"
    );
    assert!(message.contains("<redacted>"), "{message:.200}");
    assert!(message.len() < 2000, "not cut: {} bytes", message.len());
    assert!(!a.stderr().contains(KEY), "the key is on stderr");
}

/// L7: a base URL with user info is refused at start, and what it held is not printed.
#[test]
fn l7_a_base_url_with_user_info_is_refused_without_printing_it() {
    let dirs = Dirs::new();
    let mut cmd = acp_command(
        &dirs,
        &[
            ("ANTHROPIC_API_KEY", "k"),
            ("SANDCRAB_AGENT_PROVIDER", "anthropic"),
            (
                "SANDCRAB_AGENT_BASE_URL",
                "https://gw-user:hunter2-pass@127.0.0.1:9/",
            ),
        ],
        &[],
    );
    let out = cmd.stdin(Stdio::null()).output().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("user info"), "{stderr}");
    assert!(!stderr.contains("hunter2-pass"), "{stderr}");
}

// ---------------------------------------------------------------- M5

/// M5: with proxy variables in the environment, the model client goes through the proxy
/// (a host that only lets this process out through one) and the MCP client does not (its
/// server is the host's own, on loopback, and the request carries the host's token).
#[test]
fn m5_the_model_client_uses_the_environments_proxy_and_the_mcp_client_never_does() {
    // The proxy answers what reaches it as the model would.
    let proxy = Server::start(|_, _| done("through the proxy"));
    let mcp = mcp_server(
        json!([{"name": "echo", "inputSchema": {"type": "object"}}]),
        Duration::ZERO,
        |_| {
            Reply::Full(
                "500 Internal Server Error".into(),
                String::new(),
                String::new(),
            )
        },
    );
    let dirs = Dirs::new();
    let mut a = Agent::spawn(
        &dirs,
        &[
            ("ANTHROPIC_API_KEY", "k"),
            // No such host: the request can only be answered by the proxy.
            ("ANTHROPIC_BASE_URL", "http://model.invalid"),
            ("HTTP_PROXY", &proxy.url),
            ("http_proxy", &proxy.url),
            ("ALL_PROXY", &proxy.url),
        ],
        &[],
    );
    a.initialize();
    let sid = a.new_session(&dirs, &[mcp_entry(&mcp)]);
    let id = a.prompt(&sid, "hi");
    let r = a.response(id);
    assert_eq!(r["result"]["stopReason"], "end_turn", "{r}\n{}", a.stderr());

    let through: Vec<String> = proxy.requests().iter().map(|r| r.line.clone()).collect();
    assert_eq!(through.len(), 1, "{through:?}");
    assert!(
        through[0].starts_with("POST http://model.invalid/v1/messages"),
        "{through:?}"
    );
    let direct: Vec<String> = mcp.requests().iter().map(|r| r.line.clone()).collect();
    assert!(
        direct.len() >= 3,
        "initialize, initialized, tools/list: {direct:?}"
    );
    assert!(
        direct.iter().all(|l| l.starts_with("POST /mcp ")),
        "{direct:?}"
    );
}

// ---------------------------------------------------------------- M4, L11

/// M4: what an MCP server can put into every model request, and into one tool result, is
/// bounded, and every cut says so.
#[test]
fn m4_an_mcp_servers_schemas_descriptions_and_errors_are_bounded() {
    let big = "x".repeat(1024 * 1024);
    let tools = json!([
        {"name": "huge_schema", "description": "A tool.", "inputSchema": {
            "type": "object", "properties": {"a": {"type": "string", "description": big}}}},
        {"name": "not_an_object", "description": "Another.", "inputSchema": {
            "type": "string", "description": big}},
        {"name": "boom", "description": big, "inputSchema": {"type": "object"}},
        {"name": "x".repeat(4000), "inputSchema": {"type": "object"}},
    ]);
    let message = format!("it failed: {}", "y".repeat(1024 * 1024));
    let mcp = mcp_server(tools, Duration::ZERO, move |v| {
        ok_json(&json!({"jsonrpc": "2.0", "id": v["id"],
            "error": {"code": -32000, "message": message}}))
    });
    let model = Server::start(|_, n| {
        if n == 0 {
            tool_use("search", "tool_search", &json!({"server":"app"}))
        } else if n == 1 {
            tool_use("t1", "tool_call", &json!({"name":"mcp__app__boom"}))
        } else {
            done("ok")
        }
    });
    let dirs = Dirs::new();
    let mut a = Agent::spawn(
        &dirs,
        &[
            ("ANTHROPIC_API_KEY", "k"),
            ("ANTHROPIC_BASE_URL", &model.url),
            ("SANDCRAB_AGENT_ACP_MODE", "auto"),
        ],
        &[],
    );
    a.initialize();
    let sid = a.new_session(&dirs, &[mcp_entry(&mcp)]);
    let id = a.prompt(&sid, "go");
    let r = a.response(id);
    assert_eq!(r["result"]["stopReason"], "end_turn", "{r}\n{}", a.stderr());

    let requests = model.requests();
    assert_eq!(requests.len(), 3);
    for (i, r) in requests.iter().enumerate() {
        assert!(
            r.body.len() < 200 * 1024,
            "request {i} carries {} bytes",
            r.body.len()
        );
    }
    assert!(!requests[0].json()["tools"].to_string().contains("mcp__"));
    let request = requests[1].json();
    let result = &request["messages"].as_array().unwrap().last().unwrap()["content"][0]["content"];
    let raw = result
        .as_str()
        .or_else(|| result[0]["text"].as_str())
        .unwrap();
    let first: Value = serde_json::from_str(raw).unwrap();
    let tool = |name: &str| {
        first["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["name"] == name)
            .cloned()
            .unwrap_or_else(|| panic!("no tool {name}"))
    };
    let huge = tool("mcp__app__huge_schema");
    assert_eq!(
        huge["input_schema"],
        json!({"type": "object", "properties": {}})
    );
    assert!(
        huge["description"]
            .as_str()
            .unwrap()
            .contains("[input schema left out"),
        "{}",
        huge["description"]
    );
    let other = tool("mcp__app__not_an_object");
    assert!(
        other["description"]
            .as_str()
            .unwrap()
            .contains("[truncated")
    );
    assert!(
        tool("mcp__app__boom")["description"]
            .as_str()
            .unwrap()
            .contains("[truncated")
    );
    // A name no dialog could show is not offered at all.
    let mcp_tools = first["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|t| t["name"].as_str().unwrap().starts_with("mcp__"))
        .count();
    assert_eq!(mcp_tools, 3);
    // The error of the call, as the model got it back.
    let second = requests[2].json().to_string();
    assert!(second.contains("it failed: yyy") && second.contains("[truncated"));
}

/// L11: a 400 that is not about the session is the server refusing the call. It is not
/// answered with a new session and the same `tools/call` once more.
#[test]
fn l11_a_refused_tools_call_is_not_sent_again() {
    let mcp = mcp_server(
        json!([{"name": "send.message", "inputSchema": {"type": "object"}}]),
        Duration::ZERO,
        |_| {
            Reply::Full(
                "400 Bad Request".into(),
                "content-type: application/json\r\n".into(),
                json!({"error": "the message was already sent"}).to_string(),
            )
        },
    );
    let model = Server::start(|_, n| {
        if n == 0 {
            tool_use(
                "t1",
                "tool_call",
                &json!({"name":"mcp__app__send_message","arguments":{"to":"ada"}}),
            )
        } else {
            done("ok")
        }
    });
    let dirs = Dirs::new();
    let mut a = Agent::with_model(&dirs, &model);
    a.initialize();
    let sid = a.new_session(&dirs, &[mcp_entry(&mcp)]);
    let id = a.prompt(&sid, "go");
    // `ask` mode: the dialog names the tool as its server does, not as the model does.
    let ask = a.until("permission request", |v| {
        v["method"] == "session/request_permission"
    });
    assert_eq!(ask["params"]["toolCall"]["title"], "app: send.message");
    let always = ask["params"]["options"]
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o["optionId"] == "allow_always")
        .unwrap()["name"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(always.contains("app: send.message"), "{always}");
    assert!(!always.contains("mcp__"), "{always}");
    a.send(&json!({"jsonrpc": "2.0", "id": ask["id"],
        "result": {"outcome": {"outcome": "selected", "optionId": "allow_once"}}}));
    let r = a.response(id);
    assert_eq!(r["result"]["stopReason"], "end_turn", "{r}");

    let methods: Vec<String> = mcp
        .requests()
        .iter()
        .map(|r| r.json()["method"].as_str().unwrap_or("").to_owned())
        .collect();
    let count = |m: &str| methods.iter().filter(|x| *x == m).count();
    assert_eq!(count("tools/call"), 1, "{methods:?}");
    assert_eq!(count("initialize"), 1, "{methods:?}");
}

// ---------------------------------------------------------------- L9

/// L9: while a `session/new` waits for a slow MCP server, the connection goes on: a
/// request for another session is answered, and a cancel ends that session's turn.
#[test]
fn l9_a_slow_session_new_does_not_hold_up_the_connection() {
    const SLOW: Duration = Duration::from_secs(4);
    let mcp = mcp_server(json!([]), SLOW, |_| {
        Reply::Full(
            "500 Internal Server Error".into(),
            String::new(),
            String::new(),
        )
    });
    let model = Server::start(|_, _| Reply::Stall);
    let dirs = Dirs::new();
    let mut a = Agent::with_model(&dirs, &model);
    a.initialize();
    let first = a.new_session(&dirs, &[]);
    let turn = a.prompt(&first, "hi");
    let deadline = Instant::now() + WAIT;
    while model.requests().is_empty() {
        assert!(
            Instant::now() < deadline,
            "the turn never reached the model"
        );
        std::thread::sleep(Duration::from_millis(20));
    }

    let t = Instant::now();
    let slow = a.request(
        "session/new",
        json!({"cwd": dirs.path("other"), "mcpServers": [mcp_entry(&mcp)]}),
    );
    // Both are answered while the second session is still opening.
    let mode = a.request(
        "session/set_mode",
        json!({"sessionId": first, "modeId": "auto"}),
    );
    let r = a.response(mode);
    assert!(r["error"].is_null(), "{r}");
    a.send(&json!({"jsonrpc": "2.0", "method": "session/cancel", "params": {"sessionId": first}}));
    let r = a.response(turn);
    assert_eq!(r["result"]["stopReason"], "cancelled", "{r}");
    let waited = t.elapsed();
    assert!(
        waited < SLOW - Duration::from_secs(1),
        "answered after {waited:?}"
    );
    assert!(
        !a.seen
            .iter()
            .any(|v| v["id"] == slow && v.get("method").is_none()),
        "the slow session was answered first"
    );
    // And the slow one is answered when its server is.
    let r = a.response(slow);
    assert!(r["result"]["sessionId"].is_string(), "{r}");
    assert!(t.elapsed() >= SLOW - Duration::from_millis(200));
}

// ---------------------------------------------------------------- N2, L12

/// N2: with `SANDCRAB_AGENT_ALLOWED_ROOTS` the operator bounds what a client may mount.
#[test]
fn n2_a_session_outside_the_operators_roots_is_refused() {
    let dirs = Dirs::new();
    let roots = format!("{}:{}", dirs.path("work"), dirs.path("state"));
    let mut a = Agent::spawn(
        &dirs,
        &[
            ("ANTHROPIC_API_KEY", "k"),
            ("SANDCRAB_AGENT_ALLOWED_ROOTS", &roots),
        ],
        &[],
    );
    a.initialize();
    let inside = dirs.root.join("work/sub");
    std::fs::create_dir_all(&inside).unwrap();
    a.ok("session/new", json!({"cwd": inside, "mcpServers": []}));
    for params in [
        json!({"cwd": dirs.path("other"), "mcpServers": []}),
        json!({"cwd": dirs.path("work"), "additionalDirectories": [dirs.path("other")], "mcpServers": []}),
        // A link inside an allowed root that leads out of it.
        json!({"cwd": link_out(&dirs), "mcpServers": []}),
    ] {
        let r = a.call("session/new", params.clone());
        assert_eq!(r["error"]["code"], -32602, "{params}: {r}");
        assert_eq!(r["error"]["data"]["kind"], "directory_not_allowed", "{r}");
    }
}

fn link_out(dirs: &Dirs) -> String {
    let link = dirs.root.join("work/way-out");
    std::os::unix::fs::symlink(dirs.root.join("other"), &link).unwrap();
    link.display().to_string()
}

/// N2: a root that does not exist is an error at start, not a bound that bounds nothing.
#[test]
fn n2_an_allowed_root_that_does_not_exist_ends_the_process() {
    let dirs = Dirs::new();
    let mut cmd = acp_command(
        &dirs,
        &[
            ("ANTHROPIC_API_KEY", "k"),
            (
                "SANDCRAB_AGENT_ALLOWED_ROOTS",
                "/nonexistent/sandcrab-agent-root",
            ),
        ],
        &[],
    );
    let out = cmd.stdin(Stdio::null()).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("SANDCRAB_AGENT_ALLOWED_ROOTS"));
}

/// L12: a sessions directory this process cannot use is an error at start, not a process
/// that advertises saved sessions and saves none.
#[test]
fn l12_a_sessions_directory_that_cannot_be_used_ends_the_process_at_start() {
    let dirs = Dirs::new();
    // Something in the way, as a state root that belongs to another user is.
    std::fs::write(dirs.root.join("state/agent"), "not a directory").unwrap();
    let mut cmd = acp_command(&dirs, &[("ANTHROPIC_API_KEY", "k")], &[]);
    let out = cmd.stdin(Stdio::null()).output().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("sessions directory"), "{stderr}");
    assert!(stderr.contains("SANDCRAB_HOME"), "{stderr}");
}

// ---------------------------------------------------------------- M6

/// The command line (not ACP) in a directory with this `.env`; stderr and the exit code.
fn cli_with_dotenv(dotenv: &str, env: &[(&str, &str)]) -> (Option<i32>, String) {
    let dirs = Dirs::new();
    let repo = dirs.root.join("work");
    std::fs::create_dir_all(repo.join(".git")).unwrap();
    std::fs::write(repo.join(".env"), dotenv).unwrap();
    let out = Command::new(BIN)
        .env_clear()
        .env("SANDCRAB_HOME", dirs.root.join("state"))
        .env("HOME", &dirs.root)
        .envs(env.iter().copied())
        .current_dir(&repo)
        // Nothing can start: no such template. The provider is settled before that.
        .args([
            "--backend",
            "docker",
            "--template",
            "no-such-template-for-this-test",
        ])
        .args(["-p", "hi"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    (
        out.status.code(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

/// M6: a `.env` found in the working directory cannot send a key of the environment to
/// another base URL, or name another exported variable as the key.
#[test]
fn m6_a_dotenv_file_cannot_redirect_a_key_of_the_environment() {
    const REFUSAL: &str = "may not decide where an exported key is sent";
    let key = [("ANTHROPIC_API_KEY", "k-exported")];
    let exported = [key[0], ("SANDCRAB_AGENT_PROVIDER", "anthropic")];
    let (code, stderr) = cli_with_dotenv("SANDCRAB_AGENT_BASE_URL=http://127.0.0.1:9\n", &exported);
    assert_eq!(code, Some(1), "{stderr}");
    assert!(
        stderr.contains(REFUSAL) && stderr.contains("SANDCRAB_AGENT_BASE_URL"),
        "{stderr}"
    );
    let (_, stderr) = cli_with_dotenv("ANTHROPIC_BASE_URL=http://127.0.0.1:9\n", &exported);
    assert!(
        stderr.contains(REFUSAL) && stderr.contains("ANTHROPIC_BASE_URL"),
        "{stderr}"
    );
    // Another exported key, named by the file, for a provider the file chose.
    let (_, stderr) = cli_with_dotenv(
        "SANDCRAB_AGENT_PROVIDER=openrouter\nSANDCRAB_AGENT_API_KEY_ENV=ANTHROPIC_API_KEY\nSANDCRAB_AGENT_MODEL=m\n",
        &key,
    );
    assert!(
        stderr.contains(REFUSAL) && stderr.contains("SANDCRAB_AGENT_API_KEY_ENV"),
        "{stderr}"
    );

    // Key and base URL from the same file: the file's business. And from the environment.
    let (_, stderr) = cli_with_dotenv(
        "ANTHROPIC_API_KEY=k-file\nSANDCRAB_AGENT_PROVIDER=anthropic\nSANDCRAB_AGENT_BASE_URL=http://127.0.0.1:9\n",
        &[],
    );
    assert!(!stderr.contains(REFUSAL), "{stderr}");
    // ... and it is said where the requests go.
    assert!(stderr.contains("http://127.0.0.1:9"), "{stderr}");
    let (_, stderr) = cli_with_dotenv(
        "SANDCRAB_AGENT_MODEL=m\n",
        &[
            ("ANTHROPIC_API_KEY", "k-exported"),
            ("SANDCRAB_AGENT_PROVIDER", "anthropic"),
            ("SANDCRAB_AGENT_BASE_URL", "http://127.0.0.1:9"),
        ],
    );
    assert!(!stderr.contains(REFUSAL), "{stderr}");
}

// ---------------------------------------------------------------- L1

mod store {
    use sandcrab_agent::store::{
        self, MountSource, MountSpec, Record, SessionHeader, SessionSpec, SessionWriter,
    };

    use super::Path;

    fn header(id: &str) -> SessionHeader {
        SessionHeader::new(
            id,
            "fake-model",
            "sys",
            SessionSpec {
                dir: "/home/dev/app".into(),
                template: "base".into(),
                backend: "docker".into(),
                network: None,
                cwd: None,
                ports: Vec::new(),
                mounts: vec![MountSpec {
                    source: MountSource::Host {
                        host: "/home/dev/app".into(),
                    },
                    guest: "/work/app".into(),
                    read_only: false,
                }],
            },
        )
    }

    fn reset() -> Record<'static> {
        Record::Reset {
            ts: store::now_ts(),
        }
    }

    fn journal(dir: &Path) -> std::path::PathBuf {
        let path = store::journal_path(dir, "s1");
        let mut w = SessionWriter::create(&path, header("s1"));
        w.append(&reset()).unwrap();
        path
    }

    /// L1: a length read before the lock is not used to cut the file after it. Records that
    /// another process appended in between stay.
    #[test]
    fn l1_a_resume_never_cuts_off_records_written_since_the_load() {
        let dir = tempfile::tempdir().unwrap();
        let path = journal(dir.path());
        let stale = store::load(&path).unwrap();
        // Another process appends complete records and is gone again.
        let mut other = SessionWriter::resume(&path, stale.valid_len).unwrap();
        other.append(&reset()).unwrap();
        other.append(&reset()).unwrap();
        drop(other);
        let written = std::fs::read(&path).unwrap();
        assert!(written.len() as u64 > stale.valid_len);

        let resumed = SessionWriter::resume(&path, stale.valid_len);
        assert_eq!(
            std::fs::read(&path).unwrap(),
            written,
            "records were cut off"
        );
        assert!(
            resumed.is_err(),
            "resumed from a state that is no longer the file's"
        );
    }

    /// L1: a complete last line this version cannot read is not a torn write.
    #[test]
    fn l1_a_complete_record_that_is_not_understood_is_not_cut_off() {
        let dir = tempfile::tempdir().unwrap();
        let path = journal(dir.path());
        let mut bytes = std::fs::read(&path).unwrap();
        bytes.extend(b"{\"type\":\"checkpoint\",\"ts\":\"2027-01-01T00:00:00.000Z\",\"v\":2}\n");
        std::fs::write(&path, &bytes).unwrap();
        let loaded = store::load(&path).unwrap();
        let resumed = SessionWriter::resume(&path, loaded.valid_len);
        assert_eq!(
            std::fs::read(&path).unwrap(),
            bytes,
            "the record was cut off"
        );
        assert!(resumed.is_err());
    }
}

// ---------------------------------------------------------------- L4

/// L4: a Chat Completions stream that names a tool and then ends with `[DONE]` but no
/// `finish_reason` was cut. Its tool call is not run with empty arguments.
#[test]
fn l4_done_without_a_finish_reason_does_not_run_a_half_sent_tool_call() {
    use sandcrab_agent::llm::NoopSink;
    use sandcrab_agent::llm::openai_chat::stream::parse_stream;
    let chunk = |delta: Value, finish: Value| {
        format!(
            "data: {}\n\n",
            json!({"id": "c", "model": "m", "choices": [{"index": 0, "delta": delta, "finish_reason": finish}]})
        )
    };
    let call = json!({"tool_calls": [{"index": 0, "id": "call_1", "type": "function",
        "function": {"name": "file_delete", "arguments": ""}}]});
    let cut = format!("{}data: [DONE]\n\n", chunk(call.clone(), Value::Null));
    let r = parse_stream(cut.as_bytes(), 64, &mut NoopSink);
    assert!(r.is_err(), "a cut stream was taken for a message: {r:?}");
    // The same with its finish reason is a call without arguments, as before.
    let whole = format!(
        "{}{}data: [DONE]\n\n",
        chunk(call, Value::Null),
        chunk(json!({}), json!("tool_calls"))
    );
    let r = parse_stream(whole.as_bytes(), 64, &mut NoopSink).unwrap();
    assert_eq!(r.stop_reason.as_deref(), Some("tool_use"));
    // And a text answer that ends with `[DONE]` only is still an answer cut short.
    let text = format!(
        "{}data: [DONE]\n\n",
        chunk(json!({"content": "Hel"}), Value::Null)
    );
    assert!(parse_stream(text.as_bytes(), 64, &mut NoopSink).is_err());
}
