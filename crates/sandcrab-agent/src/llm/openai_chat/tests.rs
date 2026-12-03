//! The client over real HTTP against a loopback server: no network, no key.

use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::*;
use crate::llm::provider::StaticKey;

const PARALLEL: &str =
    include_str!("../../../tests/fixtures/openai-compatible/parallel_tool_calls.sse");
const FINAL_TEXT: &str = include_str!("../../../tests/fixtures/openai-compatible/final_text.sse");
const REASONING: &str =
    include_str!("../../../tests/fixtures/openai-compatible/reasoning_content.sse");

/// Lower case: request heads are compared in lower case.
const KEY: &str = "oc_sk_test-secret-0123456789";

struct Canned {
    status: u16,
    /// Extra header lines, each ending in `\r\n`.
    headers: &'static str,
    body: String,
}

fn sse(body: &str) -> Canned {
    Canned {
        status: 200,
        headers: "content-type: text/event-stream\r\n",
        body: body.to_owned(),
    }
}

fn error(status: u16, headers: &'static str, body: &str) -> Canned {
    Canned {
        status,
        headers,
        body: body.to_owned(),
    }
}

/// A loopback HTTP server that answers one request per connection with the next canned
/// response (a 200 body in two parts); returns its base URL (with `/v1`) and, once all are
/// served, the requests it received: lower-cased head and JSON body.
async fn serve(responses: Vec<Canned>) -> (String, tokio::task::JoinHandle<Vec<(String, Value)>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    let served = tokio::spawn(async move {
        let mut seen = Vec::new();
        for canned in responses {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = Vec::new();
            let request = loop {
                let mut chunk = [0u8; 4096];
                let n = sock.read(&mut chunk).await.unwrap();
                assert!(n > 0, "request cut short");
                buf.extend_from_slice(&chunk[..n]);
                let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") else {
                    continue;
                };
                let head = String::from_utf8_lossy(&buf[..end]).to_ascii_lowercase();
                let len: usize = head
                    .lines()
                    .find_map(|l| l.strip_prefix("content-length:"))
                    .map(|v| v.trim().parse().unwrap())
                    .unwrap();
                if buf.len() >= end + 4 + len {
                    let json = serde_json::from_slice(&buf[end + 4..end + 4 + len]).unwrap();
                    break (head, json);
                }
            };
            seen.push(request);
            let head = format!(
                "HTTP/1.1 {} X\r\n{}content-length: {}\r\nconnection: close\r\n\r\n",
                canned.status,
                canned.headers,
                canned.body.len()
            );
            let (a, b) = canned.body.as_bytes().split_at(canned.body.len() / 2);
            sock.write_all(head.as_bytes()).await.unwrap();
            sock.write_all(a).await.unwrap();
            sock.flush().await.unwrap();
            tokio::time::sleep(Duration::from_millis(10)).await;
            sock.write_all(b).await.unwrap();
            sock.shutdown().await.unwrap();
        }
        seen
    });
    (url, served)
}

fn client(base_url: &str, key: Option<&str>) -> OpenAiChatClient {
    let mut cfg = OpenAiChatConfig::new(base_url, "example-model");
    cfg.provider = "opencode".into();
    cfg.token = key.map(|k| {
        Arc::new(StaticKey::new(Secret::new(k), "$OPENCODE_API_KEY")) as Arc<dyn TokenSource>
    });
    OpenAiChatClient::new(cfg).unwrap()
}

fn tool_defs() -> Vec<Value> {
    vec![
        json!({"name": "bash", "description": "Run a command",
               "input_schema": {"type": "object", "properties": {"command": {"type": "string"}}}}),
        json!({"name": "file_read", "description": "Read a file",
               "input_schema": {"type": "object", "properties": {"path": {"type": "string"}}}}),
    ]
}

/// Drain a stream: every event's `Debug` text, the event names, and the result.
async fn drain(mut stream: LlmStream) -> (String, Vec<String>, Result<Response, LlmError>) {
    let mut debug = String::new();
    let mut names = Vec::new();
    while let Some(ev) = stream.next().await {
        debug.push_str(&format!("{ev:?}\n"));
        match ev {
            Ok(LlmEvent::Done(r)) => return (debug, names, Ok(*r)),
            Ok(ev) => names.push(match ev {
                LlmEvent::RequestSent => "sent".to_owned(),
                LlmEvent::FirstByte => "first_byte".to_owned(),
                LlmEvent::Started => "started".to_owned(),
                LlmEvent::BlockStart { index, kind } => format!("start:{index}:{kind}"),
                LlmEvent::TextDelta(_) => "text".to_owned(),
                LlmEvent::ThinkingDelta(_) => "thinking".to_owned(),
                LlmEvent::BlockStop { index, .. } => format!("stop:{index}"),
                LlmEvent::Retry { attempt, wait, .. } => {
                    format!("retry:{attempt}:{}", wait.as_secs())
                }
                LlmEvent::Done(_) => unreachable!(),
            }),
            Err(e) => return (debug, names, Err(e)),
        }
    }
    panic!("the stream ended without a result");
}

/// A whole tool-calling exchange: the first request carries the tools, the answer streams
/// two parallel calls; the second request carries the assistant message and both tool
/// results in Chat Completions shape, and the answer is text.
#[tokio::test]
async fn a_tool_turn_round_trips_in_chat_shape() {
    let (url, served) = serve(vec![sse(PARALLEL), sse(FINAL_TEXT)]).await;
    let c = client(&url, Some(KEY));
    let tools = tool_defs();
    let mut history = vec![json!({"role": "user", "content": "what is in /work?"})];

    let req = Request {
        system: "You are a coding agent.",
        tools: &tools,
        messages: &history,
    };
    let first_body = c.build_body(&req);
    let (debug1, mut names, resp) = drain(c.send(&req)).await;
    let resp = resp.unwrap();
    assert_eq!(names[..3], ["sent", "first_byte", "started"]);
    names.dedup();
    assert_eq!(
        names,
        [
            "sent",
            "first_byte",
            "started",
            "start:0:text",
            "text",
            "stop:0",
            "start:1:tool_use",
            "start:2:tool_use",
            "stop:1",
            "stop:2",
        ]
    );
    assert_eq!(resp.stop_reason.as_deref(), Some("tool_use"));
    assert_eq!(
        resp.content[1]["input"],
        json!({"command": "ls -la /work", "timeout_ms": 5000})
    );
    assert_eq!(resp.content[2]["input"], json!({"path": "/work/README.md"}));
    assert_eq!(resp.usage.cache_read_input_tokens, 1000);
    assert_eq!(resp.usage.input_tokens, 200);
    assert_eq!(resp.usage.output_tokens, 45);

    // What the engine does next: echo the assistant content, answer both calls.
    history.push(json!({"role": "assistant", "content": resp.content}));
    history.push(json!({"role": "user", "content": [
        {"type": "tool_result", "tool_use_id": "call_a1", "content": "a.png\nb.txt"},
        {"type": "tool_result", "tool_use_id": "call_b2", "is_error": true, "content": "no such file"},
    ]}));
    let req = Request {
        system: "You are a coding agent.",
        tools: &tools,
        messages: &history,
    };
    let (debug2, _, resp) = drain(c.send(&req)).await;
    let resp = resp.unwrap();
    assert_eq!(resp.stop_reason.as_deref(), Some("end_turn"));
    assert_eq!(
        resp.content,
        [json!({"type": "text", "text": "There are two files: a.png and b.txt."})]
    );

    let seen = served.await.unwrap();
    let (head, body) = &seen[0];
    assert!(head.starts_with("post /v1/chat/completions "), "{head}");
    assert!(
        head.contains(&format!("authorization: bearer {KEY}")),
        "{head}"
    );
    assert!(head.contains("accept: text/event-stream"));
    assert!(head.contains("content-type: application/json"));
    // Nothing Anthropic-specific leaves on this path.
    assert!(
        !head.contains("x-api-key") && !head.contains("anthropic-"),
        "{head}"
    );
    assert_eq!(body, &first_body);
    assert_eq!(body["model"], "example-model");
    assert_eq!(body["stream_options"]["include_usage"], true);
    assert_eq!(
        body["messages"][0],
        json!({"role": "system", "content": "You are a coding agent."})
    );
    assert_eq!(body["tools"][1]["function"]["name"], "file_read");
    assert!(!body.to_string().contains("cache_control"));

    let (_, body) = &seen[1];
    let m = body["messages"].as_array().unwrap();
    let roles: Vec<&str> = m.iter().map(|m| m["role"].as_str().unwrap()).collect();
    assert_eq!(roles, ["system", "user", "assistant", "tool", "tool"]);
    assert_eq!(m[2]["content"], "I'll check both.");
    assert_eq!(m[2]["tool_calls"][0]["id"], "call_a1");
    assert_eq!(m[2]["tool_calls"][1]["function"]["name"], "file_read");
    let args = m[2]["tool_calls"][0]["function"]["arguments"]
        .as_str()
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(args).unwrap(),
        json!({"command": "ls -la /work", "timeout_ms": 5000})
    );
    assert_eq!(
        m[3],
        json!({"role": "tool", "tool_call_id": "call_a1", "content": "a.png\nb.txt"})
    );
    assert_eq!(m[4]["tool_call_id"], "call_b2");

    // The key is in the request and nowhere else.
    let shown = format!("{debug1}{debug2}{c:?}{:?}", c.config());
    assert!(!shown.contains(KEY), "{shown}");
    assert!(!seen.iter().any(|(_, b)| b.to_string().contains(KEY)));
}

#[tokio::test]
async fn reasoning_streams_as_thinking_and_stays_home_by_default() {
    let (url, served) = serve(vec![sse(REASONING), sse(FINAL_TEXT), sse(FINAL_TEXT)]).await;
    let c = client(&url, None);
    let mut history = vec![json!({"role": "user", "content": "hi"})];
    let req = Request {
        system: "s",
        tools: &[],
        messages: &history,
    };
    let (_, mut names, resp) = drain(c.send(&req)).await;
    let resp = resp.unwrap();
    names.dedup();
    assert_eq!(
        names[3..],
        [
            "start:0:thinking",
            "thinking",
            "stop:0",
            "start:1:text",
            "text",
            "stop:1"
        ]
    );
    assert_eq!(resp.content[0]["type"], "thinking");
    assert_eq!(resp.content[0]["reasoning_field"], "reasoning_content");

    history.push(json!({"role": "assistant", "content": resp.content}));
    history.push(json!({"role": "user", "content": "again"}));
    let req = Request {
        system: "s",
        tools: &[],
        messages: &history,
    };
    drain(c.send(&req)).await.2.unwrap();
    // The same history through a client that echoes reasoning.
    let mut cfg = c.config().clone();
    cfg.echo_reasoning = true;
    cfg.extra_headers
        .push(("x-opencode-session".into(), "ses_test".into()));
    let echoing = OpenAiChatClient::new(cfg).unwrap();
    drain(echoing.send(&req)).await.2.unwrap();

    let seen = served.await.unwrap();
    // No key configured: no Authorization header at all.
    assert!(!seen[0].0.contains("authorization"), "{}", seen[0].0);
    let plain = &seen[1].1["messages"][2];
    assert_eq!(plain["content"], "Hello!");
    assert!(plain.get("reasoning_content").is_none());
    let echoed = &seen[2].1["messages"][2];
    assert_eq!(
        echoed["reasoning_content"],
        "The user wants a greeting. Keep it short."
    );
    assert!(seen[2].0.contains("x-opencode-session: ses_test"));
}

fn assert_no_key(e: &LlmError) {
    let shown = format!("{e} {e:?}");
    assert!(!shown.contains(KEY), "{shown}");
}

#[tokio::test]
async fn http_errors_map_to_actionable_errors() {
    let (url, served) = serve(vec![
        // A server that echoes the key it was given.
        error(
            401,
            "",
            &format!(r#"{{"error":{{"message":"Incorrect API key provided: {KEY}","type":"invalid_request_error","code":"invalid_api_key"}}}}"#),
        ),
        error(
            402,
            "",
            r#"{"error":{"code":402,"message":"Insufficient credits. Add more to continue."}}"#,
        ),
        error(
            404,
            "",
            r#"{"error":{"message":"The model `example-model` does not exist","type":"invalid_request_error","code":"model_not_found"}}"#,
        ),
        error(
            400,
            "",
            r#"{"error":{"message":"Unrecognized request argument supplied: reasoning_effort","type":"invalid_request_error","param":null}}"#,
        ),
    ])
    .await;
    let c = client(&url, Some(KEY));
    let req = Request {
        system: "s",
        tools: &[],
        messages: &[json!({"role": "user", "content": "hi"})],
    };

    let (debug, names, res) = drain(c.send(&req)).await;
    let e = res.unwrap_err();
    assert_eq!(names, ["sent"], "not retried");
    assert!(
        matches!(&e, LlmError::Api { status: 401, kind, .. } if kind == "authentication_error"),
        "{e}"
    );
    let msg = e.to_string();
    assert!(
        msg.contains("$OPENCODE_API_KEY") && msg.contains("<redacted>"),
        "{msg}"
    );
    assert_no_key(&e);
    assert!(!debug.contains(KEY), "{debug}");

    let (_, names, res) = drain(c.send(&req)).await;
    let e = res.unwrap_err();
    assert_eq!(names, ["sent"], "not retried");
    assert!(
        matches!(&e, LlmError::Api { status: 402, kind, .. } if kind == KIND_NO_CREDITS),
        "{e}"
    );
    assert!(e.to_string().contains("add credits"), "{e}");
    assert!(!e.is_retryable() && !e.is_request_rejection());

    let e = drain(c.send(&req)).await.2.unwrap_err();
    assert!(
        matches!(&e, LlmError::Api { status: 404, kind, .. } if kind == KIND_MODEL),
        "{e}"
    );
    assert!(
        e.to_string()
            .contains("model `example-model` is not available")
            && e.to_string().contains("--model"),
        "{e}"
    );

    let e = drain(c.send(&req)).await.2.unwrap_err();
    assert!(e.is_request_rejection());
    assert!(
        e.to_string()
            .contains("rejected the request field `reasoning_effort`: run without --effort"),
        "{e}"
    );
    assert_no_key(&e);
    assert_eq!(served.await.unwrap().len(), 4);
}

/// 429 with `Retry-After`: announced, waited, sent again with the same bytes.
#[tokio::test]
async fn rate_limits_are_retried_after_the_given_wait() {
    let (url, served) = serve(vec![
        error(
            429,
            "retry-after: 0\r\n",
            r#"{"error":{"message":"Rate limit reached","type":"rate_limit_error"}}"#,
        ),
        sse(FINAL_TEXT),
    ])
    .await;
    let c = client(&url, Some(KEY));
    let req = Request {
        system: "s",
        tools: &[],
        messages: &[json!({"role": "user", "content": "hi"})],
    };
    let (debug, names, res) = drain(c.send(&req)).await;
    assert_eq!(res.unwrap().stop_reason.as_deref(), Some("end_turn"));
    assert_eq!(names[..3], ["sent", "retry:1:0", "sent"]);
    assert!(debug.contains("rate_limit_error") && debug.contains("rate limited by opencode"));
    assert!(!debug.contains(KEY));
    let seen = served.await.unwrap();
    assert_eq!(seen[0].1, seen[1].1);
}

fn ctx() -> ErrorContext<'static> {
    ErrorContext {
        provider: "openrouter",
        model: "vendor/model",
        base_url: "https://example.test/v1",
        key_origin: Some("$OPENROUTER_API_KEY"),
    }
}

#[test]
fn error_bodies_of_every_shape_classify() {
    let api = |status, body: &str| api_error(status, body, None, &ctx());
    let kind = |e: &LlmError| match e {
        LlmError::Api { kind, .. } => kind.clone(),
        other => panic!("{other}"),
    };

    // Out of quota answered as 429: not a rate limit, not retried.
    let e = api(
        429,
        r#"{"error":{"message":"You exceeded your current quota, please check your plan and billing details.","type":"insufficient_quota","code":"insufficient_quota"}}"#,
    );
    assert_eq!(kind(&e), KIND_NO_CREDITS);
    assert!(!e.is_retryable());
    assert!(e.to_string().contains("behind $OPENROUTER_API_KEY"), "{e}");
    // A plain rate limit keeps its retry hint.
    let e = api_error(
        429,
        r#"{"error":{"message":"slow down","code":429}}"#,
        Some(Duration::from_secs(7)),
        &ctx(),
    );
    assert_eq!(kind(&e), "rate_limit_error");
    assert!(e.is_retryable());
    assert_eq!(e.retry_after(), Some(Duration::from_secs(7)));

    // Model errors: by code, by wording, as 400 or 404.
    for (status, body) in [
        (
            404,
            r#"{"error":{"message":"No endpoints found for vendor/model.","code":404}}"#,
        ),
        (
            400,
            r#"{"error":{"message":"vendor/model is not a valid model ID","code":400}}"#,
        ),
        (400, r#"{"error":{"message":"x","code":"model_not_found"}}"#),
        (
            404,
            r#"{"type":"error","error":{"type":"not_found_error","message":"model: vendor/model not found"}}"#,
        ),
    ] {
        let e = api(status, body);
        assert_eq!(kind(&e), KIND_MODEL, "{body}");
        assert!(e.to_string().contains("--model"), "{e}");
    }
    // A 404 that is not about the model: the URL is the suspect.
    let e = api(404, "404 page not found");
    assert_eq!(kind(&e), "not_found_error");
    assert!(
        e.to_string()
            .contains("https://example.test/v1/chat/completions")
            && e.to_string().contains("--base-url"),
        "{e}"
    );

    // 403 without a credit problem; no key configured.
    let e = api(403, r#"{"error":"forbidden"}"#);
    assert_eq!(kind(&e), "permission_error");
    assert!(e.to_string().contains("(server: forbidden)"), "{e}");
    let no_key = ErrorContext {
        key_origin: None,
        ..ctx()
    };
    let e = api_error(401, r#"{"detail":"Not authenticated"}"#, None, &no_key);
    assert!(e.to_string().contains("--api-key-env"), "{e}");

    // The server names the parameter.
    let e = api(
        400,
        r#"{"error":{"message":"Unsupported parameter","type":"invalid_request_error","param":"max_tokens"}}"#,
    );
    assert!(
        e.to_string()
            .contains("rejected the request field `max_tokens`: run without --max-tokens"),
        "{e}"
    );
    let e = api(
        400,
        r#"{"error":{"message":"messages.3.content.0.cache_control: Extra inputs are not permitted"}}"#,
    );
    assert!(e.to_string().contains("run without --cache-control"), "{e}");
    // An image refusal is still seen as one by the engine.
    let e = api(
        400,
        r#"{"error":{"message":"image_url is not supported by this model"}}"#,
    );
    assert!(e.is_image_rejection(), "{e}");
    // Anything else passes through; 5xx is retried.
    let e = api(
        400,
        r#"{"error":{"message":"context length exceeded","type":"invalid_request_error"}}"#,
    );
    assert_eq!(
        e.to_string(),
        "API error (HTTP 400, invalid_request_error): context length exceeded"
    );
    let e = api(503, "upstream unavailable");
    assert_eq!(kind(&e), "http_error");
    assert!(e.is_retryable());
}

#[test]
fn stream_errors_normalize_for_retries() {
    let kind = |v: Value| match stream_error(&v) {
        LlmError::StreamApi { kind, .. } => kind,
        other => panic!("{other}"),
    };
    assert_eq!(
        kind(json!({"error": {"message": "x", "code": 502}})),
        "api_error"
    );
    assert_eq!(
        kind(json!({"error": {"message": "x", "type": "server_error"}})),
        "api_error"
    );
    assert_eq!(
        kind(json!({"error": {"message": "x", "code": 429}})),
        "rate_limit_error"
    );
    assert_eq!(
        kind(json!({"error": {"message": "x", "type": "invalid_request_error"}})),
        "invalid_request_error"
    );
    assert_eq!(kind(json!({"error": "boom"})), "unknown");
    assert!(stream_error(&json!({"error": {"code": 502}})).is_retryable());
    assert!(!stream_error(&json!({"error": {"type": "invalid_request_error"}})).is_retryable());
}

#[test]
fn config_is_checked_and_shows_no_key() {
    assert!(OpenAiChatClient::new(OpenAiChatConfig::new("localhost:1/v1", "m")).is_err());
    assert!(OpenAiChatClient::new(OpenAiChatConfig::new("http://localhost:1/v1", " ")).is_err());
    let c = client("http://127.0.0.1:1/v1/", Some(KEY));
    assert_eq!(c.url(), "http://127.0.0.1:1/v1/chat/completions");
    let shown = format!("{c:?}");
    assert!(!shown.contains(KEY), "{shown}");
    assert!(shown.contains("<redacted>") && shown.contains("$OPENCODE_API_KEY"));
}
