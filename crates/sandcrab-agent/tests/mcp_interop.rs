//! The MCP client against a real server: the official TypeScript SDK's streamable HTTP
//! transport (`tests/fixtures/mcp-server`), with and without sessions, answering in JSON
//! and in SSE. No model, no sandbox.
//!
//! The tests that need Node are ignored by default and skip, saying why, when Node or the
//! fixture's dependencies are missing:
//!
//! ```sh
//! (cd crates/sandcrab-agent/tests/fixtures/mcp-server && npm ci)
//! cargo test -p sandcrab-agent --test mcp_interop -- --ignored
//! ```
#![cfg(unix)]

#[path = "support/node_mcp.rs"]
mod node_mcp;

use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

use node_mcp::{NodeMcp, TOKEN};
use sandcrab_agent::engine::{CancelSource, CancelToken};
use sandcrab_agent::mcp::{
    HttpServer, McpError, McpTools, RESULT_TEXT_MAX, TOOL_NAME_MAX, exposed_names,
};
use serde_json::{Value, json};

const CONNECT: Duration = Duration::from_secs(20);

/// Sessions or none, SSE or JSON answers.
const MODES: [&[&str]; 4] = [
    &[],
    &["--json"],
    &["--stateless"],
    &["--stateless", "--json"],
];

fn server(url: &str) -> HttpServer {
    HttpServer::new(
        "app",
        url,
        vec![("Authorization".into(), format!("Bearer {TOKEN}"))],
    )
}

async fn connect(node: &NodeMcp) -> McpTools {
    McpTools::connect(&[server(&node.url())], CONNECT)
        .await
        .expect("connect")
}

async fn call(tools: &McpTools, name: &str, input: Value) -> Value {
    tools
        .call(name, input, &CancelToken::never())
        .await
        .unwrap_or_else(|| panic!("`{name}` is not a tool of the session"))
}

fn content(v: &Value) -> &str {
    v["content"]
        .as_str()
        .unwrap_or_else(|| panic!("not a result: {v}"))
}

/// Wait until the server reports `key` == `want`.
fn wait_state(node: &NodeMcp, key: &str, want: u64) -> Value {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let state = node.state();
        if state[key].as_u64() == Some(want) {
            return state;
        }
        assert!(
            Instant::now() < deadline,
            "`{key}` never became {want}: {state}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs Node and `npm ci` in tests/fixtures/mcp-server"]
async fn every_mode_of_the_sdk_server_lists_and_runs_the_tools() {
    if node_mcp::skip() {
        return;
    }
    let long = format!("long_{}", "n".repeat(80));
    let listed = [
        "echo",
        "structured",
        "image",
        "fail",
        "slow",
        "progress",
        "large",
        "whoami",
        "ask_client",
        "add_tool",
        "send.message",
        "send_message",
        "files/read all",
        long.as_str(),
        "schema_draft",
        "schema_union",
    ];
    let expected = exposed_names("app", &listed);
    for mode in MODES {
        let node = NodeMcp::start(mode);
        let tools = connect(&node).await;

        // Every tool the server lists reaches the model, under a name a model API takes.
        assert_eq!(tools.names(), expected, "{mode:?}");
        let unique: HashSet<String> = tools.names().into_iter().collect();
        assert_eq!(unique.len(), listed.len());
        for n in tools.names() {
            assert!(
                n.len() <= TOOL_NAME_MAX
                    && n.chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'),
                "{n}"
            );
        }
        let origins = tools.origins();
        let dotted = &expected[10];
        assert_ne!(dotted, "mcp__app__send_message");
        assert_eq!(origins[dotted], ("app".into(), "send.message".into()));
        assert_eq!(
            origins["mcp__app__send_message"],
            ("app".into(), "send_message".into())
        );
        // Schemas: nothing at the top that makes a model API refuse the request.
        for d in tools.definitions() {
            let s = &d["input_schema"];
            assert_eq!(s["type"], "object", "{d}");
            assert!(s["properties"].is_object(), "{d}");
            for key in ["$schema", "anyOf", "oneOf", "allOf"] {
                assert!(s.get(key).is_none(), "{key} in {d}");
            }
        }
        let union = tools
            .definitions()
            .iter()
            .find(|d| d["name"] == "mcp__app__schema_union")
            .unwrap();
        assert!(
            union["description"]
                .as_str()
                .unwrap()
                .contains("must also satisfy")
        );
        assert!(union["input_schema"]["properties"]["a"].is_object());

        // Text, structured content, an image, a failure.
        let r = call(&tools, "mcp__app__echo", json!({"text": "hi"})).await;
        assert_eq!(content(&r), "echo: hi", "{mode:?}");
        let r = call(&tools, "mcp__app__structured", json!({})).await;
        let v: Value = serde_json::from_str(content(&r)).unwrap();
        assert_eq!(v, json!({"answer": 42, "unit": "crabs"}));
        let r = call(&tools, "mcp__app__image", json!({})).await;
        assert_eq!(
            content(&r),
            "one pixel\n[image content not shown (image/png)]"
        );
        let r = call(&tools, "mcp__app__fail", json!({})).await;
        assert_eq!(r["error"]["code"], "mcp_tool_error", "{r}");
        assert_eq!(r["error"]["message"], "the tool failed on purpose");
        // Notifications before the answer (they only arrive on an SSE answer).
        let r = call(&tools, "mcp__app__progress", json!({"steps": 4})).await;
        assert_eq!(content(&r), "done after 4 steps");
        // A result larger than what the model is given, and one of several megabytes.
        let r = call(&tools, "mcp__app__large", json!({"bytes": 200_000})).await;
        let text = content(&r);
        assert!(
            text.len() < RESULT_TEXT_MAX + 100 && text.contains("[truncated: 65536 of 200000"),
            "{} bytes",
            text.len()
        );
        let r = call(&tools, "mcp__app__large", json!({"bytes": 4_000_000})).await;
        assert!(content(&r).contains("of 4000000 bytes shown]"));
        // The names that were changed for the model reach the right tool.
        let r = call(&tools, dotted, json!({"to": "ada"})).await;
        assert_eq!(content(&r), "sent to ada");
        let r = call(&tools, "mcp__app__send_message", json!({})).await;
        assert_eq!(content(&r), "called send_message");
        let r = call(&tools, "mcp__app__files_read_all", json!({})).await;
        assert_eq!(content(&r), "called files/read all");
        let r = call(&tools, &expected[13], json!({})).await;
        assert_eq!(content(&r), format!("called {long}"));
        // A server that quotes the caller's credentials: not passed on.
        let r = call(&tools, "mcp__app__whoami", json!({})).await;
        assert_eq!(content(&r), "you sent: [redacted]");
        // A changed tool list does not disturb the session.
        let r = call(&tools, "mcp__app__add_tool", json!({})).await;
        assert_eq!(content(&r), "a tool was added");
        let r = call(&tools, "mcp__app__echo", json!({"text": "again"})).await;
        assert_eq!(content(&r), "echo: again");
        assert!(
            tools
                .call("mcp__app__added_1", json!({}), &CancelToken::never())
                .await
                .is_none()
        );

        // Closing the session tells a server that keeps sessions.
        let stateful = !mode.contains(&"--stateless");
        tools.close().await;
        let state = node.state();
        if stateful {
            assert_eq!(state["deleted"], 1, "{mode:?}: {state}");
            assert_eq!(state["sessions"], 0, "{mode:?}: {state}");
        } else {
            assert_eq!(state["deleted"], 0, "{mode:?}: {state}");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs Node and `npm ci` in tests/fixtures/mcp-server"]
async fn wrong_credentials_fail_the_connect_without_quoting_them() {
    if node_mcp::skip() {
        return;
    }
    let node = NodeMcp::start(&[]);
    let wrong = HttpServer::new(
        "app",
        node.url(),
        vec![(
            "Authorization".into(),
            "Bearer wrong-token-0123456789".into(),
        )],
    );
    let e = McpTools::connect(&[wrong], CONNECT).await.unwrap_err();
    assert_eq!(
        e,
        McpError::Http {
            server: "app".into(),
            url: node.url(),
            status: 401
        }
    );
    assert!(!e.to_string().contains("wrong-token"));
    // One good server and one bad one: no session, and the good one is not left with one.
    let e = McpTools::connect(
        &[
            server(&node.url()),
            HttpServer::new("down", "http://127.0.0.1:1/mcp", Vec::new()),
        ],
        CONNECT,
    )
    .await
    .unwrap_err();
    assert_eq!(e.server(), "down");
    assert!(e.to_string().contains("cannot connect"), "{e}");
    wait_state(&node, "sessions", 0);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs Node and `npm ci` in tests/fixtures/mcp-server"]
async fn a_session_the_server_forgot_is_opened_again_and_the_call_goes_through() {
    if node_mcp::skip() {
        return;
    }
    // 404 is the protocol's answer; 400 is what the SDK's own example server gives.
    for mode in [
        &[][..],
        &["--json"],
        &["--unknown-session", "400"],
        &["--unknown-session", "400", "--json"],
    ] {
        let node = NodeMcp::start(mode);
        let tools = Arc::new(connect(&node).await);
        let r = call(&tools, "mcp__app__echo", json!({"text": "one"})).await;
        assert_eq!(content(&r), "echo: one");

        node.forget_sessions();
        let r = call(&tools, "mcp__app__echo", json!({"text": "two"})).await;
        assert_eq!(content(&r), "echo: two", "{mode:?}");
        assert_eq!(tools.clients()[0].renewals(), 1);
        let state = node.state();
        assert_eq!(state["initialized"], 2, "{state}");
        assert_eq!(state["calls"], json!(["echo", "echo"]), "{state}");

        // Several calls find the session gone at once: one new session, every call served.
        node.forget_sessions();
        let mut calls = tokio::task::JoinSet::new();
        for n in 0..6 {
            let tools = tools.clone();
            calls.spawn(async move {
                call(&tools, "mcp__app__echo", json!({"text": n.to_string()})).await
            });
        }
        while let Some(r) = calls.join_next().await {
            let r = r.unwrap();
            assert!(content(&r).starts_with("echo: "), "{r}");
        }
        let state = node.state();
        assert_eq!(state["sessions"], 1, "{mode:?}: {state}");
        assert_eq!(tools.clients()[0].renewals(), 2);
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs Node and `npm ci` in tests/fixtures/mcp-server"]
async fn a_request_of_the_server_is_answered_and_does_not_stall_the_call() {
    if node_mcp::skip() {
        return;
    }
    let node = NodeMcp::start(&[]);
    let tools = connect(&node).await;
    let t = Instant::now();
    let r = call(&tools, "mcp__app__ask_client", json!({})).await;
    // The tool pings the client, then asks for its roots, each with a 5 s limit.
    let text = content(&r);
    assert!(text.starts_with("ping: ok; roots/list: -32601 "), "{text}");
    assert!(t.elapsed() < Duration::from_secs(3), "{:?}", t.elapsed());
    let r = call(&tools, "mcp__app__echo", json!({"text": "after"})).await;
    assert_eq!(content(&r), "echo: after");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs Node and `npm ci` in tests/fixtures/mcp-server"]
async fn a_cancelled_call_returns_at_once_and_the_server_is_told() {
    if node_mcp::skip() {
        return;
    }
    for mode in [&[][..], &["--json"], &["--stateless"]] {
        let node = NodeMcp::start(mode);
        let tools = Arc::new(connect(&node).await);
        let source = CancelSource::new();
        let token = source.token();
        let running = {
            let tools = tools.clone();
            tokio::spawn(async move {
                tools
                    .call("mcp__app__slow", json!({"ms": 30_000}), &token)
                    .await
            })
        };
        tokio::time::sleep(Duration::from_millis(400)).await;
        let t = Instant::now();
        source.cancel();
        let r = running.await.unwrap().unwrap();
        assert!(t.elapsed() < Duration::from_secs(1), "{:?}", t.elapsed());
        assert_eq!(r["cancelled"], true, "{r}");
        assert_eq!(r["error"]["code"], "cancelled");
        // `notifications/cancelled` reached the tool: its handler was aborted.
        wait_state(&node, "cancelled", 1);

        // The session goes on.
        let r = call(&tools, "mcp__app__echo", json!({"text": "next"})).await;
        assert_eq!(content(&r), "echo: next");
    }

    // A call that takes longer than allowed: the model is told, and so is the server.
    let node = NodeMcp::start(&[]);
    let tools = connect(&node)
        .await
        .with_call_timeout(Duration::from_millis(500));
    let t = Instant::now();
    let r = call(&tools, "mcp__app__slow", json!({"ms": 30_000})).await;
    assert!(t.elapsed() < Duration::from_secs(2), "{:?}", t.elapsed());
    assert_eq!(r["error"]["code"], "mcp_timeout", "{r}");
    assert!(
        r["error"]["message"]
            .as_str()
            .unwrap()
            .contains("no answer to `slow`")
    );
    wait_state(&node, "cancelled", 1);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs Node and `npm ci` in tests/fixtures/mcp-server"]
async fn a_server_that_dies_fails_the_call_and_is_found_again_when_it_is_back() {
    if node_mcp::skip() {
        return;
    }
    for mode in [&[][..], &["--stateless", "--json"]] {
        let mut node = NodeMcp::start(mode);
        let port = node.port.to_string();
        let tools = Arc::new(connect(&node).await);
        // Mid-call.
        let running = {
            let tools = tools.clone();
            tokio::spawn(async move { call(&tools, "mcp__app__slow", json!({"ms": 30_000})).await })
        };
        tokio::time::sleep(Duration::from_millis(400)).await;
        node.kill();
        let r = tokio::time::timeout(Duration::from_secs(5), running)
            .await
            .expect("the call ended with its server")
            .unwrap();
        let code = r["error"]["code"].as_str().unwrap_or("");
        assert!(
            code == "mcp_unavailable" || code == "mcp_protocol_error",
            "{mode:?}: {r}"
        );
        let message = r["error"]["message"].as_str().unwrap();
        assert!(
            message.contains("`app`") && !message.contains(TOKEN),
            "{message}"
        );
        // While it is down.
        let r = call(&tools, "mcp__app__echo", json!({"text": "down"})).await;
        assert_eq!(r["error"]["code"], "mcp_unavailable", "{r}");
        assert!(
            r["error"]["message"]
                .as_str()
                .unwrap()
                .ends_with("cannot connect")
        );
        // Back, as a new process that knows no session.
        let mut args = mode.to_vec();
        args.extend(["--port", port.as_str()]);
        let node = NodeMcp::start(&args);
        let r = call(&tools, "mcp__app__echo", json!({"text": "back"})).await;
        assert_eq!(content(&r), "echo: back", "{mode:?}");
        drop(node);
    }
}

/// A server that takes the connection and says nothing: the connect fails when its time is
/// up, and the error names the server and the bound.
#[tokio::test]
async fn a_server_that_does_not_answer_fails_the_connect_within_its_bound() {
    let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!(
        "http://{}/mcp?key=sekrit-in-the-query",
        silent.local_addr().unwrap()
    );
    let server = HttpServer::new(
        "quiet",
        url,
        vec![("Authorization".into(), format!("Bearer {TOKEN}"))],
    );
    let t = Instant::now();
    let e = McpTools::connect(&[server], Duration::from_secs(1))
        .await
        .unwrap_err();
    assert!(t.elapsed() < Duration::from_secs(3), "{:?}", t.elapsed());
    assert_eq!(
        e.to_string(),
        "MCP server `quiet`: no answer in time while connecting (1 s)"
    );
    assert_eq!(e.code(), "mcp_unavailable");

    // Nothing listens: at once, by name, without the token or the query.
    let port = silent.local_addr().unwrap().port();
    drop(silent);
    let server = HttpServer::new(
        "gone",
        format!("http://127.0.0.1:{port}/mcp?key=sekrit-in-the-query"),
        vec![("Authorization".into(), format!("Bearer {TOKEN}"))],
    );
    let t = Instant::now();
    let e = McpTools::connect(&[server], CONNECT).await.unwrap_err();
    assert!(t.elapsed() < Duration::from_secs(3), "{:?}", t.elapsed());
    assert_eq!(
        e.to_string(),
        format!("MCP server `gone` (http://127.0.0.1:{port}/mcp): cannot connect")
    );
}
