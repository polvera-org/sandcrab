//! The client over real HTTP against a loopback server that replays recorded streams: no
//! network, no key.

use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::*;
use crate::llm::provider::StaticKey;

/// Recorded from OpenRouter on 2026-12-03 (see the first lines of each file), sanitized.
macro_rules! recorded {
    ($path:literal) => {
        include_str!(concat!(
            "../../../tests/fixtures/openai-compatible/openrouter/",
            $path
        ))
    };
}

/// Hand-written: OpenRouter streams `reasoning`, other servers `reasoning_content`.
const REASONING_CONTENT: &str =
    include_str!("../../../tests/fixtures/openai-compatible/synthetic/reasoning_content.sse");

/// Lower case: request heads are compared in lower case.
const KEY: &str = "sk-or-v1-test-secret-0123456789";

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
/// response (the body in two parts); returns its base URL (with `/v1`) and, once all are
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

fn config(base_url: &str, model: &str, key: Option<&str>) -> OpenAiChatConfig {
    let mut cfg = OpenAiChatConfig::new(base_url, model);
    cfg.provider = "openrouter".into();
    cfg.token = key.map(|k| {
        Arc::new(StaticKey::new(Secret::new(k), "$OPENROUTER_API_KEY")) as Arc<dyn TokenSource>
    });
    cfg
}

fn client(base_url: &str, key: Option<&str>) -> OpenAiChatClient {
    OpenAiChatClient::new(config(base_url, "example-model", key)).unwrap()
}

fn tool_defs() -> Vec<Value> {
    vec![
        json!({"name": "bash", "description": "Run a shell command",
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
        debug += &format!("{ev:?}\n");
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

/// What the engine does after a response that calls tools: echo the assistant content and
/// answer every call.
fn answer_tools(history: &mut Vec<Value>, resp: &Response, output: &str) {
    history.push(json!({"role": "assistant", "content": resp.content}));
    let results: Vec<Value> = resp
        .content
        .iter()
        .filter(|b| b["type"] == "tool_use")
        .map(|b| json!({"type": "tool_result", "tool_use_id": b["id"], "content": output}))
        .collect();
    history.push(json!({"role": "user", "content": results}));
}

/// A whole recorded exchange replayed through the client: the request with tools, the
/// streamed tool call, the follow-up request carrying the call and its result in Chat
/// Completions shape, and the final text.
#[tokio::test]
async fn a_recorded_tool_turn_round_trips_in_chat_shape() {
    let (url, served) = serve(vec![
        sse(recorded!("gpt/tool_call.sse")),
        sse(recorded!("gpt/tool_result_followup.sse")),
    ])
    .await;
    let c = client(&url, Some(KEY));
    let tools = tool_defs();
    let mut history =
        vec![json!({"role": "user", "content": "Run `ls /work` with the bash tool."})];

    let req = Request {
        system: "You are a coding agent. Use the tools.",
        tools: &tools,
        messages: &history,
    };
    let first_body = c.build_body(&req);
    let (debug1, mut names, resp) = drain(c.send(&req)).await;
    let resp = resp.unwrap();
    names.dedup();
    assert_eq!(
        names,
        [
            "sent",
            "first_byte",
            "started",
            "start:0:tool_use",
            "stop:0"
        ]
    );
    assert_eq!(resp.stop_reason.as_deref(), Some("tool_use"));
    assert_eq!(
        resp.content,
        [
            json!({"type": "tool_use", "id": "call_fixture_1", "name": "bash",
                "input": {"command": "ls /work"}})
        ]
    );
    assert_eq!(resp.model, "openai/gpt-5.4-nano");
    assert_eq!(
        (resp.usage.input_tokens, resp.usage.output_tokens),
        (83, 20)
    );
    assert_eq!(resp.usage.cost_nanousd, Some(41_600));

    answer_tools(&mut history, &resp, "a.png\nb.txt");
    let req = Request {
        system: "You are a coding agent. Use the tools.",
        tools: &tools,
        messages: &history,
    };
    let (debug2, _, resp) = drain(c.send(&req)).await;
    let resp = resp.unwrap();
    assert_eq!(resp.stop_reason.as_deref(), Some("end_turn"));
    assert_eq!(
        resp.content,
        [json!({"type": "text", "text": "`ls /work` output:\n```\na.png\nb.txt\n```"})]
    );
    assert_eq!(resp.usage.cost_nanousd, Some(48_800));

    let seen = served.await.unwrap();
    let (head, body) = &seen[0];
    assert!(head.starts_with("post /v1/chat/completions "), "{head}");
    assert!(
        head.contains(&format!("authorization: bearer {KEY}")),
        "{head}"
    );
    assert!(head.contains("accept: text/event-stream"));
    assert!(head.contains("content-type: application/json"));
    // Nothing Anthropic-specific, and no other provider's header, leaves on this path.
    for foreign in ["x-api-key", "anthropic-", "x-opencode-session"] {
        assert!(!head.contains(foreign), "{foreign}: {head}");
    }
    assert_eq!(body, &first_body);
    assert_eq!(body["model"], "example-model");
    assert_eq!(body["stream_options"]["include_usage"], true);
    assert_eq!(
        body["messages"][0],
        json!({"role": "system", "content": "You are a coding agent. Use the tools."})
    );
    assert_eq!(body["tools"][1]["function"]["name"], "file_read");
    assert!(!body.to_string().contains("cache_control"));

    let (_, body) = &seen[1];
    assert_eq!(
        body["messages"],
        json!([
            {"role": "system", "content": "You are a coding agent. Use the tools."},
            {"role": "user", "content": "Run `ls /work` with the bash tool."},
            {"role": "assistant", "content": null, "tool_calls": [{
                "id": "call_fixture_1", "type": "function",
                "function": {"name": "bash", "arguments": "{\"command\":\"ls /work\"}"},
            }]},
            {"role": "tool", "tool_call_id": "call_fixture_1", "content": "a.png\nb.txt"},
        ])
    );

    // The key is in the request header and nowhere else.
    let shown = format!("{debug1}{debug2}{c:?}{:?}", c.config());
    assert!(!shown.contains(KEY), "{shown}");
    assert!(!seen.iter().any(|(_, b)| b.to_string().contains(KEY)));
}

/// A recorded reasoning model over two tool-calling steps: with the echo on (the
/// `openrouter` default) its `reasoning_details` go back exactly as they arrived, merged;
/// with it off, nothing of the reasoning is sent. Cache breakpoints ride on the same
/// requests when they are on.
#[tokio::test]
async fn recorded_reasoning_details_go_back_unchanged_when_echoed() {
    let (url, served) = serve(vec![
        sse(recorded!("deepseek/tool_call.sse")),
        sse(recorded!("deepseek/tool_result_followup.sse")),
        sse(recorded!("deepseek/tool_result_followup.sse")),
    ])
    .await;
    let mut cfg = config(&url, "deepseek/deepseek-v4.1-flash", None);
    cfg.echo_reasoning = true;
    cfg.cache_control = true;
    let echoing = OpenAiChatClient::new(cfg.clone()).unwrap();
    cfg.echo_reasoning = false;
    cfg.cache_control = false;
    let silent = OpenAiChatClient::new(cfg).unwrap();

    let tools = tool_defs();
    let mut history =
        vec![json!({"role": "user", "content": "Run `ls /work` with the bash tool."})];
    let req = Request {
        system: "sys",
        tools: &tools,
        messages: &history,
    };
    let (_, mut names, resp) = drain(echoing.send(&req)).await;
    let resp = resp.unwrap();
    names.dedup();
    assert_eq!(
        names[3..],
        [
            "start:0:thinking",
            "thinking",
            "stop:0",
            "start:1:tool_use",
            "stop:1"
        ]
    );
    let thought = "The user wants me to run ls /work with bash tool. Let me do that.";
    let details =
        json!([{"type": "reasoning.text", "text": thought, "format": "unknown", "index": 0}]);
    assert_eq!(resp.content[0]["reasoning_details"], details);

    answer_tools(&mut history, &resp, "a.png\nb.txt");
    let req = Request {
        system: "sys",
        tools: &tools,
        messages: &history,
    };
    let resp = drain(echoing.send(&req)).await.2.unwrap();
    assert_eq!(resp.stop_reason.as_deref(), Some("end_turn"));
    assert_eq!(resp.content[0]["type"], "thinking");
    assert_eq!(
        resp.content[1]["text"],
        "`/work` contains two entries:\n\n- `a.png`\n- `b.txt`"
    );
    drain(silent.send(&req)).await.2.unwrap();

    let seen = served.await.unwrap();
    // No key configured: no Authorization header at all.
    assert!(!seen[0].0.contains("authorization"), "{}", seen[0].0);

    let m = seen[1].1["messages"].as_array().unwrap();
    let assistant = &m[2];
    assert_eq!(assistant["reasoning_details"], details);
    assert!(assistant.get("reasoning").is_none(), "one form, not both");
    assert_eq!(assistant["tool_calls"][0]["id"], "call_fixture_1");
    assert_eq!(assistant["content"], Value::Null);
    // Breakpoints: the system prompt and the end of the history.
    assert_eq!(m[0]["content"][0]["cache_control"]["type"], "ephemeral");
    assert_eq!(m[3]["role"], "tool");
    assert_eq!(m[3]["content"][0]["cache_control"]["type"], "ephemeral");
    assert_eq!(m[3]["content"][0]["text"], "a.png\nb.txt");

    let body = &seen[2].1;
    let assistant = &body["messages"][2];
    assert!(assistant.get("reasoning_details").is_none() && assistant.get("reasoning").is_none());
    assert_eq!(assistant["tool_calls"][0]["id"], "call_fixture_1");
    assert!(!body.to_string().contains("cache_control"));
}

/// A server that streams `reasoning_content` (synthetic): shown as thinking, and echoed in
/// that same field when asked.
#[tokio::test]
async fn reasoning_content_is_echoed_in_its_own_field() {
    let (url, served) = serve(vec![
        sse(REASONING_CONTENT),
        sse(recorded!("gpt/tool_result_followup.sse")),
    ])
    .await;
    let mut cfg = config(&url, "m", None);
    cfg.echo_reasoning = true;
    cfg.extra_headers
        .push(("x-opencode-session".into(), "ses_test".into()));
    let c = OpenAiChatClient::new(cfg).unwrap();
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
    history.push(json!({"role": "assistant", "content": resp.content}));
    history.push(json!({"role": "user", "content": "again"}));
    let req = Request {
        system: "s",
        tools: &[],
        messages: &history,
    };
    drain(c.send(&req)).await.2.unwrap();

    let seen = served.await.unwrap();
    let echoed = &seen[1].1["messages"][2];
    assert_eq!(echoed["content"], "Hello!");
    assert_eq!(
        echoed["reasoning_content"],
        "The user wants a greeting. Keep it short."
    );
    assert!(seen[1].0.contains("x-opencode-session: ses_test"));
}

fn assert_no_key(e: &LlmError) {
    let shown = format!("{e} {e:?}");
    assert!(!shown.contains(KEY), "{shown}");
}

/// Error answers. The unknown-model body is recorded; the others are written from the
/// providers' documented shapes (no recording exists).
#[tokio::test]
async fn http_errors_map_to_actionable_errors() {
    let (url, served) = serve(vec![
        error(400, "", recorded!("error_unknown_model.json")),
        // A server that echoes the key it was given.
        error(
            401,
            "",
            &format!(
                r#"{{"error":{{"message":"Incorrect API key provided: {KEY}","type":"invalid_request_error","code":"invalid_api_key"}}}}"#
            ),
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

    // Recorded: OpenRouter answers an unknown model with HTTP 400 and a numeric code.
    let (_, names, res) = drain(c.send(&req)).await;
    let e = res.unwrap_err();
    assert_eq!(names, ["sent"], "not retried");
    assert!(
        matches!(&e, LlmError::Api { status: 400, kind, .. } if kind == KIND_MODEL),
        "{e}"
    );
    assert!(
        e.to_string()
            .contains("model `example-model` is not available at http://127.0.0.1")
            && e.to_string().contains("--model")
            && e.to_string().contains("is not a valid model ID"),
        "{e}"
    );

    let (debug, names, res) = drain(c.send(&req)).await;
    let e = res.unwrap_err();
    assert_eq!(names, ["sent"], "not retried");
    assert!(
        matches!(&e, LlmError::Api { status: 401, kind, .. } if kind == "authentication_error"),
        "{e}"
    );
    let msg = e.to_string();
    assert!(
        msg.contains("$OPENROUTER_API_KEY") && msg.contains("<redacted>"),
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

    let e = drain(c.send(&req)).await.2.unwrap_err();
    assert!(e.is_request_rejection());
    assert!(
        e.to_string()
            .contains("rejected the request field `reasoning_effort`: run without --effort"),
        "{e}"
    );
    assert_no_key(&e);
    assert_eq!(served.await.unwrap().len(), 5);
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
        sse(recorded!("claude/tool_result_followup.sse")),
    ])
    .await;
    let c = client(&url, Some(KEY));
    let req = Request {
        system: "s",
        tools: &[],
        messages: &[json!({"role": "user", "content": "hi"})],
    };
    let (debug, names, res) = drain(c.send(&req)).await;
    let resp = res.unwrap();
    assert_eq!(resp.stop_reason.as_deref(), Some("end_turn"));
    assert_eq!(
        resp.content[0]["text"],
        "The `ls /work` command returned two files: `a.png` and `b.txt`."
    );
    assert_eq!(names[..3], ["sent", "retry:1:0", "sent"]);
    assert!(debug.contains("rate_limit_error") && debug.contains("rate limited by openrouter"));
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
        path: "/chat/completions",
        optional_fields: &OPTIONAL_FIELDS,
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
        (400, recorded!("error_unknown_model.json")),
        (
            404,
            r#"{"error":{"message":"No endpoints found for vendor/model.","code":404}}"#,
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

    // Seen live from OpenRouter for a key it does not recognize.
    let e = api(
        401,
        r#"{"error":{"message":"Missing Authentication header","code":401}}"#,
    );
    assert_eq!(kind(&e), "authentication_error");
    assert!(e.to_string().contains("$OPENROUTER_API_KEY"), "{e}");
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
    assert!(e.to_string().contains("--cache-control=false"), "{e}");
    let e = api(
        400,
        r#"{"error":{"message":"Unknown field: reasoning_details"}}"#,
    );
    assert!(e.to_string().contains("--echo-reasoning=false"), "{e}");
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
    // The context window: a server without a code is read by its phrase, one with the
    // provider's code is classified from the code, whatever the message says.
    assert_eq!(e.class(), crate::llm::ErrorClass::ContextTooLong);
    let e = api(
        400,
        r#"{"error":{"message":"Please reduce the length of the messages.","type":"invalid_request_error","param":"messages","code":"context_length_exceeded"}}"#,
    );
    assert_eq!(kind(&e), crate::llm::KIND_CONTEXT);
    assert_eq!(e.class(), crate::llm::ErrorClass::ContextTooLong);
    assert!(!e.is_retryable() && e.is_request_rejection());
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
    assert_eq!(
        c.provider(),
        ProviderId {
            name: "openrouter".into(),
            base_url: "http://127.0.0.1:1/v1/".into(),
        }
    );
    let shown = format!("{c:?}");
    assert!(!shown.contains(KEY), "{shown}");
    assert!(shown.contains("<redacted>") && shown.contains("$OPENROUTER_API_KEY"));
}

/// OpenCode Go, through the real preset: the model it names, the user agent, and the
/// session header (stable inside a session, new for another one).
#[tokio::test]
async fn opencode_go_sends_its_session_header_and_default_model() {
    use crate::llm::provider::{
        ClientOptions, OPENCODE_KEY_ENV, ProviderRequest, ResolvedProvider, openai_chat_config,
        resolve,
    };
    let env = |k: &str| (k == OPENCODE_KEY_ENV).then(|| KEY.to_owned());
    let (url, served) = serve(vec![
        sse(recorded!("gpt/tool_call.sse")),
        sse(recorded!("gpt/tool_call.sse")),
        sse(recorded!("gpt/tool_call.sse")),
        sse(recorded!("gpt/tool_call.sse")),
    ])
    .await;
    // A lone OpenCode key decides the provider and the model; only the address is ours.
    let mut p: ResolvedProvider = resolve(&ProviderRequest::default(), &env).unwrap();
    assert_eq!(p.model, "kimi-k3.1-pro");
    assert_eq!(p.provider.name(), "opencode-go");
    p.base_url = url;
    let history = vec![json!({"role": "user", "content": "hi"})];
    let req = Request {
        system: "s",
        tools: &[],
        messages: &history,
    };
    let with = |p: &ResolvedProvider, session: Option<&str>| {
        let opts = ClientOptions {
            session_id: session.map(str::to_owned),
            ..ClientOptions::default()
        };
        OpenAiChatClient::new(openai_chat_config(p, &opts)).unwrap()
    };
    let one = with(&p, Some("abc123"));
    drain(one.send(&req)).await.2.unwrap();
    drain(one.send(&req)).await.2.unwrap();
    // The same session again (a client rebuilt by /model): the same header.
    drain(with(&p, Some("abc123")).send(&req)).await.2.unwrap();
    // Another session.
    drain(with(&p, Some("other-session")).send(&req))
        .await
        .2
        .unwrap();

    let seen = served.await.unwrap();
    let header = |head: &str| {
        head.lines()
            .find_map(|l| l.strip_prefix("x-opencode-session:"))
            .map(|v| v.trim().to_owned())
            .unwrap_or_default()
    };
    assert_eq!(header(&seen[0].0), "ses_abc123");
    assert_eq!(header(&seen[1].0), header(&seen[0].0));
    assert_eq!(header(&seen[2].0), header(&seen[0].0));
    assert_eq!(header(&seen[3].0), "ses_other-session");
    for (head, body) in &seen {
        assert!(
            head.contains(&format!("user-agent: crab/{}", env!("CARGO_PKG_VERSION"))),
            "{head}"
        );
        assert!(head.contains(&format!("authorization: bearer {}", KEY.to_lowercase())));
        assert_eq!(body["model"], "kimi-k3.1-pro");
    }
    // No id given (a bare client): a fresh one each time.
    let (url, served) = serve(vec![
        sse(recorded!("gpt/tool_call.sse")),
        sse(recorded!("gpt/tool_call.sse")),
    ])
    .await;
    p.base_url = url;
    drain(with(&p, None).send(&req)).await.2.unwrap();
    drain(with(&p, None).send(&req)).await.2.unwrap();
    let seen = served.await.unwrap();
    assert!(header(&seen[0].0).starts_with("ses_"));
    assert_ne!(header(&seen[0].0), header(&seen[1].0));
}

/// A 403 `EntitlementError`: the workspace has no Go subscription, which is neither a bad
/// key nor worth a retry.
#[tokio::test]
async fn opencode_go_entitlement_error_says_what_is_missing() {
    let body =
        r#"{"type":"error","error":{"type":"EntitlementError","message":"no subscription"}}"#;
    let go = ErrorContext {
        provider: "opencode-go",
        ..ctx()
    };
    let e = api_error(403, body, None, &go);
    let shown = e.to_string();
    assert!(
        shown.contains("this key's workspace has no OpenCode Go subscription"),
        "{shown}"
    );
    assert!(matches!(&e, LlmError::Api { status: 403, kind, .. } if kind == KIND_ENTITLEMENT));
    assert_eq!(e.class(), crate::llm::ErrorClass::Auth);
    assert!(!e.is_retryable());
    // Another provider's 403 with that word is not remapped; nor is another 403 of Go.
    let other = api_error(403, body, None, &ctx());
    assert!(!other.to_string().contains("OpenCode Go subscription"));
    let e = api_error(403, r#"{"error":"forbidden"}"#, None, &go);
    assert!(!e.to_string().contains("OpenCode Go subscription"), "{e}");
}
