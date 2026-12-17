//! The client over real HTTP against a loopback server that replays stream fixtures: no
//! network, no real credential. The fixtures are synthetic: written from the API reference,
//! not recorded (nothing on this path has been checked against the live service).

use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::request::REASONING_ITEM_KEY;
use super::*;
use crate::llm::provider::StaticKey;
use crate::llm::siwc::SiwcAuth;
use crate::llm::siwc::tests::{
    FakeIssuer, REFRESH_NEW, REFRESH_OLD, read_json, token_answer, write_signed_in,
};

macro_rules! synthetic {
    ($path:literal) => {
        include_str!(concat!(
            "../../../tests/fixtures/openai-responses/synthetic/",
            $path
        ))
    };
}

/// Lower case: request heads are compared in lower case.
const KEY: &str = "sk-proj-test-secret-0123456789";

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

fn config(base_url: &str, key: Option<&str>) -> OpenAiResponsesConfig {
    let mut cfg = OpenAiResponsesConfig::new(base_url, "gpt-example");
    cfg.provider = "openai".into();
    cfg.token = key.map(|k| {
        Arc::new(StaticKey::new(Secret::new(k), "$OPENAI_API_KEY")) as Arc<dyn TokenSource>
    });
    cfg
}

fn client(base_url: &str, key: Option<&str>) -> OpenAiResponsesClient {
    OpenAiResponsesClient::new(config(base_url, key)).unwrap()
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
            Err(e) => {
                debug += &format!("{e}\n");
                return (debug, names, Err(e));
            }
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

const SYSTEM: &str = "You are a coding agent. Use the tools.";

/// A whole tool-calling turn through the client: the request with tools, the streamed
/// reasoning and function call, the follow-up request carrying the reasoning item, the
/// call and its output in Responses shape, and the final text.
#[tokio::test]
async fn a_tool_turn_round_trips_in_responses_shape() {
    let (url, served) = serve(vec![
        sse(synthetic!("tool_call.sse")),
        sse(synthetic!("final_text.sse")),
        sse(synthetic!("final_text.sse")),
    ])
    .await;
    let mut cfg = config(&url, Some(KEY));
    cfg.prompt_cache_key = Some("ses-fixture".into());
    let c = OpenAiResponsesClient::new(cfg.clone()).unwrap();
    cfg.echo_reasoning = false;
    let silent = OpenAiResponsesClient::new(cfg).unwrap();
    let tools = tool_defs();
    let mut history =
        vec![json!({"role": "user", "content": "Run `ls /work` with the bash tool."})];

    let req = Request {
        system: SYSTEM,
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
            "start:0:thinking",
            "thinking",
            "stop:0",
            "start:1:tool_use",
            "stop:1"
        ]
    );
    assert_eq!(resp.stop_reason.as_deref(), Some("tool_use"));
    assert_eq!(
        resp.content[1],
        json!({"type": "tool_use", "id": "call_fixture_1", "name": "bash",
               "input": {"command": "ls /work"}})
    );
    assert_eq!(resp.model, "gpt-fixture");
    assert_eq!(
        (resp.usage.input_tokens, resp.usage.output_tokens),
        (83, 41)
    );

    answer_tools(&mut history, &resp, "a.png\nb.txt");
    let req = Request {
        system: SYSTEM,
        tools: &tools,
        messages: &history,
    };
    let (debug2, mut names, resp) = drain(c.send(&req)).await;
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
    assert_eq!(resp.stop_reason.as_deref(), Some("end_turn"));
    assert_eq!(
        resp.content[1]["text"],
        "`/work` holds `a.png` and `b.txt`."
    );
    // 192 prompt tokens, 64 of them read from the cache.
    assert_eq!(
        (
            resp.usage.input_tokens,
            resp.usage.cache_read_input_tokens,
            resp.usage.output_tokens
        ),
        (128, 64, 30)
    );
    drain(silent.send(&req)).await.2.unwrap();

    let seen = served.await.unwrap();
    let (head, body) = &seen[0];
    assert!(head.starts_with("post /v1/responses "), "{head}");
    assert!(
        head.contains(&format!("authorization: bearer {KEY}")),
        "{head}"
    );
    assert!(head.contains("accept: text/event-stream"));
    assert!(head.contains("content-type: application/json"));
    // Nothing of another provider leaves on this path.
    for foreign in [
        "x-api-key",
        "anthropic-",
        "x-opencode-session",
        "chatgpt-account-id",
        "originator",
    ] {
        assert!(!head.contains(foreign), "{foreign}: {head}");
    }
    assert_eq!(body, &first_body);
    assert_eq!(body["model"], "gpt-example");
    assert_eq!(body["stream"], true);
    assert_eq!(body["store"], false);
    assert_eq!(body["instructions"], SYSTEM);
    assert_eq!(body["include"], json!(["reasoning.encrypted_content"]));
    assert_eq!(body["prompt_cache_key"], "ses-fixture");
    assert_eq!(body["tools"][1]["name"], "file_read");
    assert_eq!(body["tools"][1]["type"], "function");
    assert!(body.get("messages").is_none() && body.get("max_output_tokens").is_none());

    // The follow-up: the reasoning item as it came (minus its id), the call, its output.
    let (_, body) = &seen[1];
    assert_eq!(
        body["input"],
        json!([
            {"type": "message", "role": "user",
             "content": [{"type": "input_text", "text": "Run `ls /work` with the bash tool."}]},
            {"type": "reasoning",
             "summary": [{"type": "summary_text", "text": "The user wants a listing."},
                         {"type": "summary_text", "text": "I will run ls."}],
             "encrypted_content": "gAAAAABfixture-encrypted-1"},
            {"type": "function_call", "call_id": "call_fixture_1", "name": "bash",
             "arguments": "{\"command\":\"ls /work\"}"},
            {"type": "function_call_output", "call_id": "call_fixture_1", "output": "a.png\nb.txt"},
        ])
    );
    // With the echo off, nothing of the reasoning is asked for or sent.
    let (_, body) = &seen[2];
    assert!(body.get("include").is_none());
    let kinds: Vec<&str> = body["input"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["type"].as_str().unwrap())
        .collect();
    assert_eq!(kinds, ["message", "function_call", "function_call_output"]);
    assert!(!body.to_string().contains("encrypted"));

    // The key is in the request header and nowhere else.
    let shown = format!("{debug1}{debug2}{c:?}{:?}", c.config());
    assert!(!shown.contains(KEY), "{shown}");
    assert!(!seen.iter().any(|(_, b)| b.to_string().contains(KEY)));
}

/// Two function calls in one response: both blocks, both answered in the next request.
#[tokio::test]
async fn parallel_function_calls_are_both_answered() {
    let (url, served) = serve(vec![
        sse(synthetic!("parallel_tool_calls.sse")),
        sse(synthetic!("final_text.sse")),
    ])
    .await;
    let c = client(&url, None);
    let tools = tool_defs();
    let mut history = vec![json!({"role": "user", "content": "Look around."})];
    let req = Request {
        system: SYSTEM,
        tools: &tools,
        messages: &history,
    };
    let (_, mut names, resp) = drain(c.send(&req)).await;
    let resp = resp.unwrap();
    names.dedup();
    assert_eq!(
        names[3..],
        [
            "start:0:text",
            "text",
            "stop:0",
            "start:1:tool_use",
            "start:2:tool_use",
            "stop:1",
            "stop:2"
        ]
    );
    assert_eq!(resp.stop_reason.as_deref(), Some("tool_use"));
    let ids: Vec<&str> = resp
        .content
        .iter()
        .filter(|b| b["type"] == "tool_use")
        .map(|b| b["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["call_a1", "call_b2"]);
    assert_eq!(
        resp.content[1]["input"],
        json!({"command": "ls -la /work", "timeout_ms": 5000})
    );
    assert_eq!(
        (
            resp.usage.input_tokens,
            resp.usage.cache_read_input_tokens,
            resp.usage.cache_creation_input_tokens
        ),
        (128, 1000, 72)
    );

    answer_tools(&mut history, &resp, "ok");
    let req = Request {
        system: SYSTEM,
        tools: &tools,
        messages: &history,
    };
    drain(c.send(&req)).await.2.unwrap();

    let seen = served.await.unwrap();
    // No key configured: no Authorization header at all.
    assert!(!seen[0].0.contains("authorization"), "{}", seen[0].0);
    assert_eq!(seen[0].1["parallel_tool_calls"], true);
    let input = seen[1].1["input"].as_array().unwrap();
    let shape: Vec<(&str, &str)> = input
        .iter()
        .map(|i| {
            (
                i["type"].as_str().unwrap(),
                i["call_id"].as_str().unwrap_or_default(),
            )
        })
        .collect();
    assert_eq!(
        shape,
        [
            ("message", ""),
            ("message", ""),
            ("function_call", "call_a1"),
            ("function_call", "call_b2"),
            ("function_call_output", "call_a1"),
            ("function_call_output", "call_b2"),
        ]
    );
    assert_eq!(
        input[1],
        json!({"type": "message", "role": "assistant",
               "content": [{"type": "output_text", "text": "I'll check both."}]})
    );
}

fn assert_no_key(e: &LlmError) {
    let shown = format!("{e} {e:?}");
    assert!(!shown.contains(KEY), "{shown}");
}

/// Error answers, written from the documented error shape (synthetic).
#[tokio::test]
async fn http_errors_map_to_actionable_errors() {
    let (url, served) = serve(vec![
        // A server that echoes the key it was given.
        error(
            401,
            "",
            &format!(
                r#"{{"error":{{"message":"Incorrect API key provided: {KEY}","type":"invalid_request_error","code":"invalid_api_key"}}}}"#
            ),
        ),
        error(
            429,
            "",
            r#"{"error":{"message":"You exceeded your current quota, please check your plan and billing details.","type":"insufficient_quota","code":"insufficient_quota"}}"#,
        ),
        error(
            404,
            "",
            r#"{"error":{"message":"The model `gpt-example` does not exist or you do not have access to it.","type":"invalid_request_error","code":"model_not_found"}}"#,
        ),
        error(
            400,
            "",
            r#"{"error":{"message":"Unsupported parameter: 'reasoning.summary' is not supported with this model.","type":"invalid_request_error","param":"reasoning.summary","code":"unsupported_parameter"}}"#,
        ),
        error(404, "", "404 page not found"),
        error(
            400,
            "",
            r#"{"error":{"message":"Unknown parameter: 'input[1].encrypted_content'.","type":"invalid_request_error","param":"input[1].encrypted_content","code":"unknown_parameter"}}"#,
        ),
    ])
    .await;
    let c = client(&url, Some(KEY));
    let req = Request {
        system: "s",
        tools: &[],
        messages: &[json!({"role": "user", "content": "hi"})],
    };

    // A fixed key has nothing to renew: one attempt.
    let (debug, names, res) = drain(c.send(&req)).await;
    let e = res.unwrap_err();
    assert_eq!(names, ["sent"], "not retried");
    assert!(
        matches!(&e, LlmError::Api { status: 401, kind, .. } if kind == "authentication_error"),
        "{e}"
    );
    let msg = e.to_string();
    assert!(
        msg.contains("$OPENAI_API_KEY") && msg.contains("<redacted>"),
        "{msg}"
    );
    assert_no_key(&e);
    assert!(!debug.contains(KEY), "{debug}");

    let (_, names, res) = drain(c.send(&req)).await;
    let e = res.unwrap_err();
    assert_eq!(names, ["sent"], "an exhausted quota is not a rate limit");
    assert!(
        matches!(&e, LlmError::Api { status: 429, kind, .. } if kind == crate::llm::openai_chat::KIND_NO_CREDITS),
        "{e}"
    );

    let e = drain(c.send(&req)).await.2.unwrap_err();
    assert!(
        matches!(&e, LlmError::Api { status: 404, kind, .. } if kind == crate::llm::openai_chat::KIND_MODEL),
        "{e}"
    );
    assert!(e.to_string().contains("--model"), "{e}");

    let e = drain(c.send(&req)).await.2.unwrap_err();
    assert!(e.is_request_rejection());
    assert!(
        e.to_string().contains(
            "rejected the request field `reasoning.summary`: set SANDCRAB_AGENT_REASONING_SUMMARY=0"
        ),
        "{e}"
    );

    // A 404 that is not about the model: the URL is the suspect, with this API's path.
    let e = drain(c.send(&req)).await.2.unwrap_err();
    assert!(
        e.to_string().contains("/v1/responses") && e.to_string().contains("--base-url"),
        "{e}"
    );

    let e = drain(c.send(&req)).await.2.unwrap_err();
    assert!(e.to_string().contains("--echo-reasoning=false"), "{e}");
    assert_no_key(&e);
    assert_eq!(served.await.unwrap().len(), 6);
}

/// 429 with `Retry-After`: announced, waited, sent again with the same bytes.
#[tokio::test]
async fn rate_limits_are_retried_after_the_given_wait() {
    let (url, served) = serve(vec![
        error(
            429,
            "retry-after: 0\r\n",
            r#"{"error":{"message":"Rate limit reached","type":"rate_limit_error","code":"rate_limit_exceeded"}}"#,
        ),
        sse(synthetic!("final_text.sse")),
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
    assert!(debug.contains("rate limited by openai"), "{debug}");
    assert!(!debug.contains(KEY));
    let seen = served.await.unwrap();
    assert_eq!(seen[0].1, seen[1].1);
}

/// A failure reported inside the stream is an error the client retries.
#[test]
fn an_in_stream_failure_is_retryable() {
    let e = stream::parse_stream(
        synthetic!("failed.sse").as_bytes(),
        64,
        &mut crate::llm::NoopSink,
    )
    .unwrap_err();
    assert!(
        matches!(&e, LlmError::StreamApi { kind, .. } if kind == "api_error"),
        "{e}"
    );
    assert!(e.is_retryable());
}

macro_rules! siwc_fixture {
    ($path:literal) => {
        include_str!(concat!("../../../tests/fixtures/siwc/", $path))
    };
}

/// The client set up as the `chatgpt` preset sets it up, on a stored sign-in.
fn chatgpt_client(base_url: &str, auth: SiwcAuth) -> OpenAiResponsesClient {
    let p = crate::llm::provider::ResolvedProvider {
        provider: crate::llm::provider::ProviderArg::Chatgpt,
        wire: crate::llm::provider::WireApi::OpenAiResponses,
        base_url: base_url.to_owned(),
        model: "gpt-example".to_owned(),
        key_env: "OPENAI_API_KEY".to_owned(),
        key: None,
        codex_auth_file: None,
        chatgpt_file: None,
        inferred: false,
        provider_saved: false,
        key_saved: false,
    };
    let mut cfg = crate::llm::provider::openai_responses_config(
        &p,
        &crate::llm::provider::ClientOptions::default(),
    )
    .unwrap();
    cfg.token = Some(Arc::new(auth));
    OpenAiResponsesClient::new(cfg).unwrap()
}

/// Everything a run could show: no token may be in it.
fn assert_no_tokens(shown: &str, tokens: &[&str]) {
    for t in tokens {
        assert!(!shown.contains(t), "a token is shown: {shown}");
    }
}

fn hi() -> [Value; 1] {
    [json!({"role": "user", "content": "hi"})]
}

/// A sign-in near expiry is refreshed before the request and the rotation stored; the
/// request carries the plan's headers and only the fields the plan endpoint takes.
#[tokio::test]
async fn a_chatgpt_request_is_plan_shaped_and_refreshes_first() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeIssuer::bind().await;
    let issuer = fake.issuer.clone();
    let soon = chrono::Utc::now().timestamp() + 60;
    let file = write_signed_in(dir.path(), &issuer, "at-plan-old", REFRESH_OLD, soon);
    let refreshes = fake.serve(vec![(
        200,
        token_answer(
            "refresh-response.json",
            &issuer,
            "n",
            "at-plan-new",
            REFRESH_NEW,
        ),
    )]);
    let (url, served) = serve(vec![sse(synthetic!("final_text.sse"))]).await;
    let c = chatgpt_client(&url, SiwcAuth::new(&file, issuer).unwrap());
    let history = hi();
    let req = Request {
        system: SYSTEM,
        tools: &tool_defs(),
        messages: &history,
    };
    let (debug, names, res) = drain(c.send(&req)).await;
    assert_eq!(res.unwrap().stop_reason.as_deref(), Some("end_turn"));
    assert_eq!(names[..2], ["sent", "first_byte"], "no retry: {names:?}");
    assert_eq!(refreshes.await.unwrap().len(), 1);

    let seen = served.await.unwrap();
    let (head, body) = &seen[0];
    assert!(head.contains("authorization: bearer at-plan-new"), "{head}");
    assert!(head.contains("originator: crab"), "{head}");
    assert_eq!(body["stream"], true);
    assert_eq!(body["store"], false);
    assert_eq!(body["instructions"], SYSTEM);
    for field in super::request::PLAN_REFUSED_FIELDS {
        assert!(body.get(field).is_none(), "{field} sent: {body}");
    }
    let roles: Vec<&Value> = body["input"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| &i["role"])
        .collect();
    assert!(!roles.iter().any(|r| *r == "system"), "{body}");

    let doc = read_json(&file);
    assert_eq!(doc["access_token"], "at-plan-new");
    assert_eq!(doc["refresh_token"], REFRESH_NEW);
    let shown = format!("{debug}{c:?}{:?}", c.config());
    assert_no_tokens(
        &shown,
        &["at-plan-old", "at-plan-new", REFRESH_OLD, REFRESH_NEW],
    );
}

/// A 401 refreshes the sign-in and the request is sent again, once per request: a second
/// 401 is the answer, and it says to sign in again.
#[tokio::test]
async fn a_chatgpt_401_refreshes_the_sign_in_once() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeIssuer::bind().await;
    let issuer = fake.issuer.clone();
    let later = chrono::Utc::now().timestamp() + 3000;
    let file = write_signed_in(dir.path(), &issuer, "at-plan-1", REFRESH_OLD, later);
    let refreshes = fake.serve(vec![
        (
            200,
            token_answer(
                "refresh-response.json",
                &issuer,
                "n",
                "at-plan-2",
                REFRESH_NEW,
            ),
        ),
        (
            200,
            token_answer(
                "refresh-response.json",
                &issuer,
                "n",
                "at-plan-3",
                "rt-third",
            ),
        ),
    ]);
    let unauthorized = siwc_fixture!("error-401-invalid-token.json");
    let (url, served) = serve(vec![
        error(401, "", unauthorized),
        sse(synthetic!("final_text.sse")),
        error(401, "", unauthorized),
        error(401, "", r#"{"detail":"bad token at-plan-3"}"#),
    ])
    .await;
    let c = chatgpt_client(&url, SiwcAuth::new(&file, issuer).unwrap());
    let history = hi();
    let req = Request {
        system: SYSTEM,
        tools: &[],
        messages: &history,
    };
    let (debug1, names, res) = drain(c.send(&req)).await;
    assert_eq!(res.unwrap().stop_reason.as_deref(), Some("end_turn"));
    assert_eq!(names[..4], ["sent", "retry:1:0", "sent", "first_byte"]);
    assert_eq!(read_json(&file)["refresh_token"], REFRESH_NEW);

    let (debug2, names, res) = drain(c.send(&req)).await;
    let e = res.unwrap_err();
    assert_eq!(
        names,
        ["sent", "retry:1:0", "sent"],
        "one renewal per request"
    );
    assert!(
        matches!(&e, LlmError::Api { status: 401, kind, .. } if kind == "authentication_error"),
        "{e}"
    );
    assert!(e.to_string().contains("crab login chatgpt"), "{e}");
    assert!(!e.is_retryable());

    let seen_refreshes = refreshes.await.unwrap();
    assert_eq!(seen_refreshes[0].form["refresh_token"], REFRESH_OLD);
    assert_eq!(seen_refreshes[1].form["refresh_token"], REFRESH_NEW);
    let seen = served.await.unwrap();
    for (request, token) in seen
        .iter()
        .zip(["at-plan-1", "at-plan-2", "at-plan-2", "at-plan-3"])
    {
        assert!(request.0.contains(token), "{}", request.0);
    }
    let shown = format!("{debug1}{debug2}{e} {e:?}{c:?}");
    assert_no_tokens(
        &shown,
        &[
            "at-plan-1",
            "at-plan-2",
            "at-plan-3",
            REFRESH_OLD,
            REFRESH_NEW,
            "rt-third",
        ],
    );
}

/// What the plan endpoint sends: an event stream without a content type, `response.metadata`
/// and usage attribution, a `{"detail"}` 400, and a plan limit with its reset time.
#[tokio::test]
async fn chatgpt_answers_are_understood() {
    let dir = tempfile::tempdir().unwrap();
    let issuer = crate::llm::siwc::Issuer::new("http://127.0.0.1:9").unwrap();
    let later = chrono::Utc::now().timestamp() + 3000;
    let file = write_signed_in(dir.path(), &issuer, "at-plan", REFRESH_OLD, later);
    let untyped = |body: &str| Canned {
        status: 200,
        headers: "",
        body: body.to_owned(),
    };
    let limit = json!({"error": {"type": "usage_limit_reached",
        "code": "subscription_sharing_usage_limit_exceeded",
        "message": "You have hit your usage limit.", "resets_in_seconds": 3600}})
    .to_string();
    let (url, served) = serve(vec![
        untyped(siwc_fixture!("stream-function-call.sse")),
        untyped(siwc_fixture!("stream-follow-up.sse")),
        error(400, "", siwc_fixture!("error-400-temperature.json")),
        error(429, "", &limit),
    ])
    .await;
    let c = chatgpt_client(&url, SiwcAuth::new(&file, issuer).unwrap());
    let mut history = hi().to_vec();
    let tools = [
        json!({"name": "get_time", "description": "Return the current time.",
        "input_schema": {"type": "object", "properties": {"timezone": {"type": "string"}}}}),
    ];
    let req = Request {
        system: SYSTEM,
        tools: &tools,
        messages: &history,
    };
    let (_, _, res) = drain(c.send(&req)).await;
    let resp = res.unwrap();
    let call = resp
        .content
        .iter()
        .find(|b| b["type"] == "tool_use")
        .unwrap();
    assert_eq!(call["name"], "get_time");
    assert_eq!(call["input"]["timezone"], "UTC");
    assert!(resp.usage.input_tokens > 0, "{:?}", resp.usage);
    answer_tools(&mut history, &resp, "12:00 UTC");
    let req = Request {
        system: SYSTEM,
        tools: &tools,
        messages: &history,
    };
    let (_, _, res) = drain(c.send(&req)).await;
    // The recorded follow-up carries `phase` and an empty text (an open question of the
    // spike): it parses and ends the turn.
    let resp = res.unwrap();
    assert_eq!(resp.stop_reason.as_deref(), Some("end_turn"), "{resp:?}");
    assert!(resp.usage.output_tokens > 0, "{resp:?}");

    let (_, _, res) = drain(c.send(&req)).await;
    let e = res.unwrap_err();
    assert!(e.to_string().contains("temperature"), "{e}");
    assert!(!e.is_retryable());

    let (_, names, res) = drain(c.send(&req)).await;
    let e = res.unwrap_err();
    assert!(!names.iter().any(|n| n.starts_with("retry")), "{names:?}");
    assert!(
        matches!(&e, LlmError::Api { kind, .. } if kind == crate::llm::openai_chat::KIND_NO_CREDITS),
        "{e}"
    );
    assert!(e.to_string().contains("usage limit"), "{e}");
    assert!(e.to_string().contains("resets"), "{e}");
    assert_eq!(served.await.unwrap().len(), 4);
}

#[test]
fn config_is_checked_and_shows_no_key() {
    assert!(OpenAiResponsesClient::new(OpenAiResponsesConfig::new("localhost:1/v1", "m")).is_err());
    assert!(
        OpenAiResponsesClient::new(OpenAiResponsesConfig::new("http://localhost:1/v1", " "))
            .is_err()
    );
    let c = client("http://127.0.0.1:1/v1/", Some(KEY));
    assert_eq!(c.url(), "http://127.0.0.1:1/v1/responses");
    assert_eq!(
        c.provider(),
        ProviderId {
            name: "openai".into(),
            base_url: "http://127.0.0.1:1/v1/".into(),
        }
    );
    let shown = format!("{c:?}");
    assert!(!shown.contains(KEY), "{shown}");
    assert!(shown.contains("<redacted>") && shown.contains("$OPENAI_API_KEY"));
    // A stored reasoning item is opaque to everything but the request builder.
    let h = [json!({"role": "assistant", "content": [
        {"type": "thinking", "thinking": "", REASONING_ITEM_KEY: {"type": "reasoning", "encrypted_content": "e"}},
        {"type": "text", "text": "ok"},
    ]})];
    let b = c.build_body(&Request {
        system: "",
        tools: &[],
        messages: &h,
    });
    assert_eq!(b["input"][0]["encrypted_content"], "e");
    assert_eq!(b["input"][0]["summary"], json!([]));
}
