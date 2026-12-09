//! The client against the recorded exchanges (`tests/fixtures/`) and against the fake
//! provider. No credentials, no network beyond loopback.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::Value;

use crate::api::{
    Bucket, Command, CommandInfo, CreateSandbox, ListQuery, NetworkPolicy, Op, PortUrl,
    SandboxInfo, Session, SessionInfo, Status, StreamLine, VercelClient, decode,
};
use crate::config::{ClientConfig, Token};
use crate::error::{ErrorKind, VercelError, classify};
use crate::limits::Limits;
use crate::testing::http::{self, Reply, Request, Response};
use crate::testing::{CommandCall, CommandOutcome, FakeProvider, Fault, GuestHost};

// ---------------------------------------------------------------------------------------
// Fixtures
// ---------------------------------------------------------------------------------------

const TOKEN: &str = "tok_fixture_s3cr3t_value";
const TEAM: &str = "team_fixture";
const PROJECT: &str = "prj_fixture";
const SESSION: &str = "sbx_fixture";
const NAME: &str = "sc-fixture-1";
const PORT_HOST: &str = "sb-fixture-port.example.invalid";
const CURSOR: &str = "cursor/fixture+1=";
const DEADLINE: Duration = Duration::from_secs(20);

fn fixtures_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

fn fixture_names() -> BTreeSet<String> {
    std::fs::read_dir(fixtures_dir())
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .filter_map(|n| n.strip_suffix(".json").map(str::to_owned))
        .collect()
}

/// One recorded exchange, with the placeholders of the fixtures' README filled in.
struct Fixture {
    method: String,
    path: String,
    query: Vec<(String, String)>,
    request_headers: BTreeMap<String, String>,
    request_body: Value,
    status: u16,
    response_headers: Vec<(String, String)>,
    response_body: Value,
}

fn load(name: &str) -> Fixture {
    let path = fixtures_dir().join(format!("{name}.json"));
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    let digest = format!("sha256:{}", "a".repeat(64));
    let text = text
        .replace("<INVALID_AUTHORIZATION>", &format!("Bearer {TOKEN}"))
        .replace("<AUTHORIZATION>", &format!("Bearer {TOKEN}"))
        .replace("<TEAM_ID>", TEAM)
        .replace("<PROJECT_ID>", PROJECT)
        .replace("<SESSION_ID>", SESSION)
        .replace("<SANDBOX_NAME>", NAME)
        .replace("<PORT_HOST>", PORT_HOST)
        .replace("<PORT_SUBDOMAIN>", "sb-fixture-port")
        .replace("cmd_<ID>", "cmd_fixture")
        .replace("sbx_<ID>", "sbx_other")
        .replace("sha256:<DIGEST>", &digest)
        .replace("<TEAM_SLUG>", "team-slug")
        .replace("<PROJECT_SLUG>", "project-slug")
        .replace("<OPAQUE>", CURSOR)
        .replace("<varies>", "7");
    assert!(
        !text.contains("<AUTH") && !text.contains("_ID>") && !text.contains("<OPAQUE"),
        "{name}: a placeholder is left"
    );
    let v: Value = serde_json::from_str(&text).unwrap();
    let headers = |v: &Value| -> Vec<(String, String)> {
        v.as_object()
            .map(|o| {
                o.iter()
                    .map(|(k, v)| (k.to_ascii_lowercase(), v.as_str().unwrap().to_owned()))
                    .collect()
            })
            .unwrap_or_default()
    };
    let target = v["request"]["path"].as_str().unwrap();
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    Fixture {
        method: v["request"]["method"].as_str().unwrap().to_owned(),
        path: path.to_owned(),
        // The cursor placeholder holds characters a real cursor may hold; the recorded
        // path shows it raw.
        query: query
            .split('&')
            .filter(|p| !p.is_empty())
            .map(|p| {
                let (k, v) = p.split_once('=').unwrap();
                (k.to_owned(), v.to_owned())
            })
            .collect(),
        request_headers: headers(&v["request"]["headers"]).into_iter().collect(),
        request_body: v["request"]["body"].clone(),
        status: u16::try_from(v["response"]["status"].as_u64().unwrap()).unwrap(),
        response_headers: headers(&v["response"]["headers"]),
        response_body: v["response"]["body"].clone(),
    }
}

impl Fixture {
    /// The recorded answer as bytes: a stream (an array of lines in the fixture) as JSON
    /// lines, anything else as one JSON document.
    fn response_bytes(&self) -> Vec<u8> {
        match &self.response_body {
            Value::Array(lines) => {
                let mut out = String::new();
                for line in lines {
                    out.push_str(&line.to_string());
                    out.push('\n');
                }
                out.into_bytes()
            }
            other => other.to_string().into_bytes(),
        }
    }

    fn response(&self) -> Response {
        Response {
            status: self.status,
            headers: self
                .response_headers
                .iter()
                .filter(|(k, _)| k != "content-length")
                .cloned()
                .collect(),
            body: self.response_bytes(),
        }
    }

    /// The size of a recorded binary upload (`"<620 bytes: up.tar.gz>"`).
    fn upload_len(&self) -> usize {
        let text = self
            .request_body
            .as_str()
            .expect("a binary body placeholder");
        text.trim_start_matches('<')
            .split(' ')
            .next()
            .unwrap()
            .parse()
            .unwrap()
    }

    /// A body of the recorded size.
    fn upload(&self) -> Vec<u8> {
        let mut body = vec![0u8; self.upload_len()];
        body[..2].copy_from_slice(&[0x1f, 0x8b]);
        body
    }
}

/// How much of a recorded request the client is expected to reproduce.
#[derive(Clone, Copy, PartialEq)]
enum Check {
    /// Method, path, query, the recorded headers and the body: all of it.
    Exact,
    /// As `Exact`, but the recording was made at `/v2/sandboxes` and the client creates at
    /// `/v3` (same body, same answer; design §5.2).
    ExactCreateAtV2,
    /// The client cannot or must not send this request (no token, a refused shape, a field
    /// it always adds). Only the answer is replayed.
    AnswerOnly,
}

struct Replay {
    fixture: Fixture,
    client: VercelClient,
    requests: Arc<Mutex<Vec<Request>>>,
    _server: http::Server,
}

fn test_client(base: String) -> VercelClient {
    VercelClient::new(ClientConfig {
        api_base: base,
        team_id: TEAM.into(),
        project_id: PROJECT.into(),
        token: Token::new(TOKEN).unwrap(),
        limits: Limits::default(),
    })
    .unwrap()
}

/// A server that answers every request with the fixture's recorded answer.
async fn replay(name: &str, seen: &mut BTreeSet<String>) -> Replay {
    assert!(seen.insert(name.to_owned()), "{name} replayed twice");
    let fixture = load(name);
    let requests = Arc::new(Mutex::new(Vec::new()));
    let response = fixture.response();
    let log = requests.clone();
    let handler: http::Handler = Arc::new(move |request| -> http::ReplyFuture {
        log.lock().unwrap().push(request);
        let response = response.clone();
        Box::pin(async move { Reply::Send(response) })
    });
    let server = http::serve(handler).await.unwrap();
    let client = test_client(format!("http://{}", server.addr));
    Replay {
        fixture,
        client,
        requests,
        _server: server,
    }
}

impl Replay {
    /// Compare what the client sent with what was recorded.
    fn check(&self, name: &str, check: Check) {
        let requests = self.requests.lock().unwrap();
        assert_eq!(requests.len(), 1, "{name}: one call, one request");
        let sent = &requests[0];
        // Whatever the mode: the token goes in the header and nowhere else.
        assert_eq!(
            sent.header("authorization"),
            Some(format!("Bearer {TOKEN}").as_str()),
            "{name}"
        );
        assert!(!sent.path.contains(TOKEN) && sent.query.iter().all(|(_, v)| !v.contains(TOKEN)));
        assert_eq!(sent.param("teamId"), Some(TEAM), "{name}");
        if check == Check::AnswerOnly {
            return;
        }
        let f = &self.fixture;
        assert_eq!(sent.method, f.method, "{name}: method");
        let recorded_path = if check == Check::ExactCreateAtV2 {
            assert_eq!(f.path, "/v2/sandboxes", "{name}");
            "/v3/sandboxes".to_owned()
        } else {
            f.path.clone()
        };
        assert_eq!(
            format!("/{}", sent.segments().join("/")),
            recorded_path,
            "{name}: path"
        );
        assert_eq!(sent.query, f.query, "{name}: query");
        for (header, value) in &f.request_headers {
            assert_eq!(
                sent.header(header),
                Some(value.as_str()),
                "{name}: header {header}"
            );
        }
        if !f.request_headers.contains_key("content-type") {
            assert_eq!(
                sent.header("content-type"),
                None,
                "{name}: no content type recorded"
            );
        }
        match &f.request_body {
            Value::Null => assert!(sent.body.is_empty(), "{name}: no body recorded"),
            Value::String(_) => assert_eq!(sent.body.len(), f.upload_len(), "{name}: upload size"),
            recorded => {
                let body: Value = serde_json::from_slice(&sent.body).unwrap();
                assert_eq!(&body, recorded, "{name}: body");
            }
        }
    }
}

fn kind<T: std::fmt::Debug>(result: Result<T, VercelError>) -> ErrorKind {
    match result {
        Err(VercelError::Api(e)) => e.kind,
        other => panic!("expected a provider refusal, got {other:?}"),
    }
}

fn api_error<T: std::fmt::Debug>(result: Result<T, VercelError>) -> crate::ApiError {
    match result {
        Err(VercelError::Api(e)) => e,
        other => panic!("expected a provider refusal, got {other:?}"),
    }
}

fn tags(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect()
}

fn spike_tags() -> BTreeMap<String, String> {
    tags(&[
        ("sandcrab", "contract-spike"),
        ("sandcrab-instance", "0011223344556677"),
    ])
}

/// The create body most of the spike's create calls used.
fn spike_create(name: &str, timeout_ms: u64, vcpus: u32) -> CreateSandbox {
    CreateSandbox {
        name: name.into(),
        image: None,
        ports: vec![8080],
        timeout: Duration::from_millis(timeout_ms),
        vcpus,
        region: Some("iad1".into()),
        network_policy: NetworkPolicy::DenyAll,
        tags: spike_tags(),
    }
}

fn prefix_query() -> ListQuery {
    ListQuery {
        name_prefix: Some("sc-contract-".into()),
        tag: None,
        limit: Some(10),
    }
}

fn deny_two() -> Vec<String> {
    vec!["1.1.1.1/32".into(), "169.254.0.0/16".into()]
}

/// Every recorded exchange goes through the client: the request it sends is the recorded
/// one, and the recorded answer becomes the right value or the right error. The last
/// assertion makes "every" literal: a fixture this test does not replay fails it.
#[tokio::test]
async fn every_recorded_exchange_round_trips() {
    use Check::{AnswerOnly, Exact, ExactCreateAtV2};
    let mut seen = BTreeSet::new();
    let s = &mut seen;

    // ---- credentials: 403, never 401
    let r = replay("auth_err_403_invalid_token", s).await;
    let out = r.client.list_page(&ListQuery::default(), None).await;
    r.check("auth_err_403_invalid_token", Exact);
    assert_eq!(kind(out), ErrorKind::Credentials);

    let r = replay("auth_err_403_missing_token", s).await;
    let out = r.client.list_page(&ListQuery::default(), None).await;
    r.check("auth_err_403_missing_token", AnswerOnly);
    let e = api_error(out);
    assert_eq!(
        (e.kind, e.status, e.code.as_str()),
        (ErrorKind::Credentials, 403, "forbidden")
    );

    // ---- create
    let r = replay("create_v2_deny_all", s).await;
    let made = r
        .client
        .create(&spike_create(NAME, 600_000, 1))
        .await
        .unwrap();
    r.check("create_v2_deny_all", ExactCreateAtV2);
    assert_eq!(made.sandbox.name, NAME);
    assert_eq!(made.sandbox.current_session_id.as_deref(), Some(SESSION));
    assert_eq!(made.session.id, SESSION);
    assert_eq!(made.session.status, Status::Running);
    assert_eq!(
        (
            made.sandbox.vcpus,
            made.sandbox.memory,
            made.session.timeout
        ),
        (1, 2048, 600_000)
    );
    assert_eq!(
        made.sandbox.image, None,
        "the legacy runtime reports no image"
    );
    assert_eq!(made.sandbox.tags, spike_tags());
    assert_eq!(
        made.sandbox.network_policy.as_ref().unwrap().mode,
        "deny-all"
    );
    assert_eq!(
        made.port_url(8080).map(PortUrl::expose),
        Some(format!("https://{PORT_HOST}").as_str())
    );
    assert!(made.port_url(9).is_none());
    assert_eq!(r.client.last_rate_limit(Bucket::Create).unwrap().limit, 20);
    assert!(r.client.last_rate_limit(Bucket::General).is_none());

    let r = replay("create_v3_image_custom_policy", s).await;
    let request = CreateSandbox {
        name: NAME.into(),
        image: Some("vercel/sandbox/universal:latest".into()),
        ports: vec![8080],
        timeout: Duration::from_secs(2400),
        vcpus: 1,
        region: Some("iad1".into()),
        network_policy: NetworkPolicy::allow_all_except(vec!["169.254.0.0/16".into()]),
        tags: tags(&[("sandcrab", "contract-spike")]),
    };
    let made = r.client.create(&request).await.unwrap();
    r.check("create_v3_image_custom_policy", Exact);
    let reported = made.sandbox.image.as_deref().unwrap();
    assert!(
        reported.starts_with("vercel/sandbox/universal@sha256:"),
        "{reported}"
    );
    let pin = crate::ImageRef::parse(reported).unwrap();
    assert!(pin.matches_reported(reported));
    let policy = made.sandbox.network_policy.unwrap();
    assert_eq!(policy.mode, "custom");
    assert_eq!(policy.allowed_domains, ["*"]);
    assert_eq!(policy.denied_cidrs, ["169.254.0.0/16"]);
    assert_eq!(made.sandbox.cwd.as_deref(), Some("/vercel"));

    // A template image pushed by templates/push-vercel.sh, by digest, with the bare
    // repository name (recorded 2026-12-03 by the live e2e in image mode). The provider
    // reports it team-scoped, with the same digest; `WORKDIR` is the session's cwd.
    let r = replay("create_v3_template_image_by_digest", s).await;
    let pinned = format!("sandcrab-base@sha256:{}", "a".repeat(64));
    let request = CreateSandbox {
        name: NAME.into(),
        image: Some(pinned.clone()),
        ports: vec![7070],
        timeout: Duration::from_secs(420),
        vcpus: 1,
        region: Some("iad1".into()),
        network_policy: NetworkPolicy::DenyAll,
        tags: tags(&[("sandcrab", "1"), ("sandcrab-instance", "e2e0808e9f144398")]),
    };
    let made = r.client.create(&request).await.unwrap();
    r.check("create_v3_template_image_by_digest", Exact);
    let reported = made.sandbox.image.as_deref().unwrap();
    assert!(
        reported.starts_with("team-slug/project-slug/sandcrab-base@sha256:"),
        "{reported}"
    );
    assert!(
        crate::ImageRef::parse(&pinned)
            .unwrap()
            .matches_reported(reported)
    );
    assert_eq!(made.sandbox.cwd.as_deref(), Some("/workspace"));
    assert_eq!(made.session.status, Status::Running);

    let r = replay("create_v3_no_image", s).await;
    let request = CreateSandbox {
        name: NAME.into(),
        image: None,
        ports: vec![],
        timeout: Duration::from_secs(120),
        vcpus: 1,
        region: Some("iad1".into()),
        network_policy: NetworkPolicy::DenyAll,
        tags: tags(&[("sandcrab", "contract-spike")]),
    };
    let made = r.client.create(&request).await.unwrap();
    r.check("create_v3_no_image", Exact);
    assert!(made.routes.is_empty());
    assert!(
        made.sandbox.image.is_some(),
        "/v3 without an image boots the managed image"
    );

    // Refusals of create. Plan limits and validation are 400; the message is the provider's.
    for (name, timeout_ms, vcpus, needle) in [
        (
            "create_err_400_timeout_over_plan",
            2_760_000,
            1,
            "45m on Hobby",
        ),
        ("create_err_400_timeout_too_small", 1, 1, ">= 1000"),
        ("create_err_400_vcpus_odd", 300_000, 3, "should be even"),
    ] {
        let r = replay(name, s).await;
        let out = r
            .client
            .create(&spike_create("sc-contract-a", timeout_ms, vcpus))
            .await;
        r.check(name, ExactCreateAtV2);
        let e = api_error(out);
        assert_eq!(
            (e.kind, e.status, e.code.as_str()),
            (ErrorKind::Refused, 400, "bad_request"),
            "{name}"
        );
        assert!(e.message.contains(needle), "{name}: {}", e.message);
    }
    for (name, needle) in [
        ("create_err_400_name_taken", "already exists"),
        ("create_err_400_tags_not_object", "`tags` should be object"),
        ("create_v2_err_400_missing_project", "projectId"),
        ("create_v2_err_400_unknown_field", "bogusField"),
        ("create_v3_err_400_missing_project", "projectId"),
        ("create_v3_err_400_unknown_field", "bogusField"),
    ] {
        let r = replay(name, s).await;
        let out = r.client.create(&spike_create(NAME, 60_000, 1)).await;
        r.check(name, AnswerOnly);
        let e = api_error(out);
        assert_eq!((e.kind, e.status), (ErrorKind::Refused, 400), "{name}");
        assert!(e.message.contains(needle), "{name}: {}", e.message);
    }
    for name in [
        "create_v2_err_404_image_not_found",
        "create_v3_err_404_image_not_found",
    ] {
        let r = replay(name, s).await;
        let out = r.client.create(&spike_create(NAME, 60_000, 1)).await;
        r.check(name, AnswerOnly);
        let e = api_error(out);
        assert_eq!(
            (e.kind, e.status, e.message.as_str()),
            (ErrorKind::ImageNotFound, 404, "Image not found.")
        );
        assert!(matches!(
            sandcrab_core::SandboxError::from(VercelError::Api(e)),
            sandcrab_core::SandboxError::Template(_)
        ));
    }

    // ---- status by session id
    let r = replay("session_get_running", s).await;
    let info = r.client.session(SESSION).await.unwrap();
    r.check("session_get_running", Exact);
    assert_eq!(info.session.status, Status::Running);
    assert_eq!(info.session.source_sandbox_name.as_deref(), Some(NAME));
    assert_eq!(info.routes[0].port, 8080);
    assert_eq!(
        r.client.last_rate_limit(Bucket::General).unwrap().limit,
        1000
    );

    for (name, reason) in [
        ("session_get_stopped_requested", "requested"),
        ("session_get_stopped_by_timeout", "timeout"),
    ] {
        let r = replay(name, s).await;
        let info = r.client.session(SESSION).await.unwrap();
        r.check(name, Exact);
        assert_eq!(info.session.status, Status::Stopped, "{name}");
        assert_eq!(info.session.stop_reason.as_deref(), Some(reason), "{name}");
        assert!(info.session.stopped_at.is_some());
    }
    for (name, id) in [
        ("session_get_err_404", "sbx_doesnotexist"),
        ("session_get_after_delete_err_404", SESSION),
        ("session_get_after_delete_while_running_err_404", SESSION),
    ] {
        let r = replay(name, s).await;
        let out = r.client.session(id).await;
        r.check(name, Exact);
        assert!(out.as_ref().unwrap_err().is_not_found(), "{name}");
        assert_eq!(kind(out), ErrorKind::NotFound);
    }

    // ---- status by name. The client always sends `resume=false`; the first recording
    // was made without it.
    let r = replay("sandbox_get_running", s).await;
    let info = r.client.sandbox(NAME).await.unwrap();
    r.check("sandbox_get_running", AnswerOnly);
    assert_eq!(info.sandbox.status, Status::Running);
    assert!(info.sandbox.expires_at.is_some());
    for name in ["sandbox_get_stopped", "sandbox_get_stopped_by_timeout"] {
        let r = replay(name, s).await;
        let info = r.client.sandbox(NAME).await.unwrap();
        r.check(name, Exact);
        assert_eq!(info.sandbox.status, Status::Stopped, "{name}");
        assert_eq!(info.session.status, Status::Stopped, "{name}");
        assert!(info.sandbox.expires_at.is_none());
    }
    let r = replay("sandbox_get_err_404", s).await;
    let out = r.client.sandbox("sc-contract-missing").await;
    r.check("sandbox_get_err_404", AnswerOnly);
    assert_eq!(kind(out), ErrorKind::NotFound);

    // ---- list
    let r = replay("list_by_name_prefix", s).await;
    let page = r.client.list_page(&prefix_query(), None).await.unwrap();
    r.check("list_by_name_prefix", Exact);
    assert_eq!(page.sandboxes.len(), 1);
    assert_eq!(page.sandboxes[0].name, NAME);
    assert_eq!(page.next, None);

    let r = replay("list_stopped_still_listed", s).await;
    let page = r.client.list_page(&prefix_query(), None).await.unwrap();
    r.check("list_stopped_still_listed", Exact);
    assert_eq!(
        page.sandboxes[0].status,
        Status::Stopped,
        "a stopped sandbox stays listed"
    );

    let r = replay("list_after_delete_empty", s).await;
    let page = r.client.list_page(&prefix_query(), None).await.unwrap();
    r.check("list_after_delete_empty", Exact);
    assert!(page.sandboxes.is_empty() && page.next.is_none());

    let r = replay("list_by_tag", s).await;
    let query = ListQuery {
        name_prefix: None,
        tag: Some(("sandcrab".into(), "contract-spike".into())),
        limit: Some(10),
    };
    let page = r.client.list_page(&query, None).await.unwrap();
    r.check("list_by_tag", Exact);
    assert_eq!(
        page.sandboxes[0].tags.get("sandcrab").map(String::as_str),
        Some("contract-spike")
    );

    let one = ListQuery {
        name_prefix: None,
        tag: None,
        limit: Some(1),
    };
    let r = replay("list_page_1", s).await;
    let page = r.client.list_page(&one, None).await.unwrap();
    r.check("list_page_1", Exact);
    assert_eq!(page.next.as_deref(), Some(CURSOR));

    let r = replay("list_page_2_last", s).await;
    let page = r.client.list_page(&one, Some(CURSOR)).await.unwrap();
    r.check("list_page_2_last", Exact);
    assert_eq!(
        page.sandboxes[0].current_session_id.as_deref(),
        Some("sbx_other")
    );
    assert_eq!(
        (page.sandboxes[0].vcpus, page.sandboxes[0].memory),
        (2, 4096)
    );

    // The client never sends a prefix without the sort; the refusal still maps.
    let r = replay("list_err_400_prefix_without_sort", s).await;
    let out = r.client.list_page(&prefix_query(), None).await;
    r.check("list_err_400_prefix_without_sort", AnswerOnly);
    assert_eq!(kind(out), ErrorKind::Refused);
    assert_eq!(r.requests.lock().unwrap()[0].param("sortBy"), Some("name"));

    // A page larger than 50 is refused by the provider (found by the live e2e: the reaper
    // asked for 100). The client never sends one; the refusal still maps.
    let r = replay("list_err_400_limit_over_50", s).await;
    let big = ListQuery {
        limit: Some(100),
        ..prefix_query()
    };
    let out = r.client.list_page(&big, None).await;
    r.check("list_err_400_limit_over_50", AnswerOnly);
    assert_eq!(kind(out), ErrorKind::Refused);
    assert_eq!(r.requests.lock().unwrap()[0].param("limit"), Some("50"));

    // ---- bootstrap files
    let r = replay("fs_mkdir", s).await;
    r.client.mkdir(SESSION, "/tmp/sc").await.unwrap();
    r.check("fs_mkdir", Exact);

    for (name, cwd) in [("fs_write", "/tmp"), ("fs_write_64mib", "/tmp")] {
        let r = replay(name, s).await;
        r.client
            .write_files(SESSION, cwd, r.fixture.upload())
            .await
            .unwrap();
        r.check(name, Exact);
    }
    for (name, cwd, needle) in [
        ("fs_write_err_400_cwd_missing", "/tmp/sc", "Cannot open"),
        ("fs_write_err_400_dotdot_entry", "/tmp/sc", "contains '..'"),
        ("fs_write_err_400_not_gzip", "/tmp", "not in gzip format"),
    ] {
        let r = replay(name, s).await;
        let out = r.client.write_files(SESSION, cwd, r.fixture.upload()).await;
        r.check(name, Exact);
        let e = api_error(out);
        assert_eq!((e.kind, e.status), (ErrorKind::Refused, 400), "{name}");
        assert!(
            e.stderr.as_deref().unwrap().contains(needle),
            "{name}: {:?}",
            e.stderr
        );
        assert!(
            e.to_string().contains(needle),
            "the guest's stderr is in the message"
        );
    }

    // ---- bootstrap command
    let r = replay("cmd_wait_logs_exit_3", s).await;
    let script = "id; echo \"home=$HOME cwd=$(pwd)\"; command -v sudo; cat /etc/os-release | head -2; uname -r; echo err >&2; exit 3";
    let out = r
        .client
        .run_command(SESSION, &Command::new("sh", ["-c", script]), DEADLINE)
        .await
        .unwrap();
    r.check("cmd_wait_logs_exit_3", Exact);
    assert_eq!(out.exit_code, 3);
    assert!(!out.success());
    assert!(
        out.stdout.starts_with("uid=1000(vercel-sandbox)"),
        "{}",
        out.stdout
    );
    assert!(out.stdout.contains("/usr/bin/sudo\n") && out.stdout.ends_with("6.18.56\n"));
    assert_eq!(out.stderr, "err\n");
    assert_eq!(out.id, "cmd_fixture");

    let r = replay("cmd_wait_sudo", s).await;
    let sudo_id = Command::new("sh", ["-c", "id; echo \"home=$HOME cwd=$(pwd)\""]).sudo();
    let out = r
        .client
        .run_command(SESSION, &sudo_id, DEADLINE)
        .await
        .unwrap();
    r.check("cmd_wait_sudo", Exact);
    assert!(out.success());
    assert!(out.stdout.starts_with("uid=0(root)"));
    assert_eq!(out.duration_ms, Some(17));

    let r = replay("cmd_sudo_err_400_no_sudo_binary", s).await;
    let out = r
        .client
        .run_command(SESSION, &Command::new("sh", ["-c", "id"]).sudo(), DEADLINE)
        .await;
    r.check("cmd_sudo_err_400_no_sudo_binary", Exact);
    let e = api_error(out);
    assert_eq!(
        (e.kind, e.code.as_str()),
        (ErrorKind::Refused, "executable_not_found")
    );

    // A template image (no `USER`, no `sudo`): commands run as root in its `WORKDIR`
    // (R13, 2026-12-03).
    let r = replay("cmd_wait_identity_template_image", s).await;
    let script = "id; echo home=$HOME cwd=$(pwd); command -v sudo || echo no-sudo; head -2 /etc/os-release; ls -ln /opt/sandcrab/crabd; /opt/sandcrab/crabd --version; ls -ldn /workspace /tmp /home/sandcrab; cat /proc/1/comm; getent passwd 1000 1001; env | sort | grep -v -i token | head -30";
    let out = r
        .client
        .run_command(SESSION, &Command::new("sh", ["-c", script]), DEADLINE)
        .await
        .unwrap();
    r.check("cmd_wait_identity_template_image", Exact);
    assert!(out.success());
    assert!(
        out.stdout.starts_with(
            "uid=0(root) gid=0(root) groups=0(root)\nhome=/home/sandcrab cwd=/workspace\nno-sudo\n"
        ),
        "{}",
        out.stdout
    );
    assert!(out.stdout.contains("crabd 0.1.0\n"), "{}", out.stdout);

    // So `crabd prepare` runs without `sudo: true` there, and starts `crabd serve` as the
    // sandbox user.
    let r = replay("cmd_prepare_as_root_template_image", s).await;
    let prepare = Command::new(
        "/opt/sandcrab/crabd",
        ["prepare", "--config", "/tmp/sandcrab-boot/prepare.json"],
    );
    let out = r
        .client
        .run_command(SESSION, &prepare, DEADLINE)
        .await
        .unwrap();
    r.check("cmd_prepare_as_root_template_image", Exact);
    assert!(out.success());
    assert!(
        out.stdout.contains("\"uid\":1001,\"gid\":1001"),
        "{}",
        out.stdout
    );

    // Recorded without `logs`; the client always asks for the output.
    let r = replay("cmd_err_400_command_failed", s).await;
    let none: [&str; 0] = [];
    let out = r
        .client
        .run_command(SESSION, &Command::new("/no/such/binary", none), DEADLINE)
        .await;
    r.check("cmd_err_400_command_failed", AnswerOnly);
    let e = api_error(out);
    assert_eq!(
        (e.kind, e.code.as_str()),
        (ErrorKind::Refused, "command_failed")
    );
    assert!(e.message.contains("no such file or directory"));

    let r = replay("cmd_err_410_sandbox_stopped", s).await;
    let out = r
        .client
        .run_command(SESSION, &Command::new("true", none), DEADLINE)
        .await;
    r.check("cmd_err_410_sandbox_stopped", AnswerOnly);
    assert_eq!(kind(out), ErrorKind::SandboxStopped);

    // ---- TTL
    let r = replay("extend_timeout", s).await;
    let session = r
        .client
        .extend_timeout(SESSION, Duration::from_secs(60))
        .await
        .unwrap();
    r.check("extend_timeout", Exact);
    assert_eq!(session.timeout, 960_000);

    let r = replay("extend_timeout_err_400_over_plan", s).await;
    let out = r
        .client
        .extend_timeout(SESSION, Duration::from_secs(3600))
        .await;
    r.check("extend_timeout_err_400_over_plan", Exact);
    let e = api_error(out);
    assert_eq!(
        (e.kind, e.status, e.code.as_str()),
        (ErrorKind::Refused, 400, "sandbox_timeout_invalid")
    );

    // ---- network policy, every form the client sends
    // Fixture, the policy sent, then the stored mode, allowed domains and denied ranges.
    type PolicyCase = (
        &'static str,
        NetworkPolicy,
        &'static str,
        Vec<&'static str>,
        Vec<&'static str>,
    );
    let cases: Vec<PolicyCase> = vec![
        (
            "policy_deny_all",
            NetworkPolicy::DenyAll,
            "deny-all",
            vec![],
            vec![],
        ),
        (
            "policy_allow_all",
            NetworkPolicy::AllowAll,
            "allow-all",
            vec![],
            vec![],
        ),
        (
            "policy_allow_domains",
            NetworkPolicy::allow_domains(vec!["example.com".into(), "*.example.org".into()]),
            "custom",
            vec!["example.com", "*.example.org"],
            vec![],
        ),
        (
            "policy_allow_star_deny_cidrs",
            NetworkPolicy::allow_all_except(deny_two()),
            "custom",
            vec!["*"],
            vec!["1.1.1.1/32", "169.254.0.0/16"],
        ),
        // `custom` without `allow` allows nothing: both forms block everything.
        (
            "policy_deny_cidrs_only_blocks_all",
            NetworkPolicy::Custom {
                allow: vec![],
                deny_subnets: deny_two(),
            },
            "custom",
            vec![],
            vec!["1.1.1.1/32", "169.254.0.0/16"],
        ),
        (
            "policy_empty_object_blocks_all",
            NetworkPolicy::Custom {
                allow: vec![],
                deny_subnets: vec![],
            },
            "custom",
            vec![],
            vec![],
        ),
    ];
    for (name, policy, mode, allowed, denied) in cases {
        let r = replay(name, s).await;
        let session = r.client.set_network_policy(SESSION, &policy).await.unwrap();
        r.check(name, Exact);
        let stored = session.network_policy.unwrap();
        assert_eq!(stored.mode, mode, "{name}");
        assert_eq!(stored.allowed_domains, allowed, "{name}");
        assert_eq!(stored.denied_cidrs, denied, "{name}");
    }
    // Two forms the client never sends: `allow-all` with denied ranges (refused) and the
    // legacy `mode: custom` body (accepted). Their answers still decode.
    let r = replay("policy_err_400_allow_all_with_denied_cidrs", s).await;
    let out = r
        .client
        .set_network_policy(SESSION, &NetworkPolicy::AllowAll)
        .await;
    r.check("policy_err_400_allow_all_with_denied_cidrs", AnswerOnly);
    assert!(api_error(out).message.contains("\"custom\" mode"));
    let r = replay("policy_legacy_custom_form", s).await;
    let session = r
        .client
        .set_network_policy(
            SESSION,
            &NetworkPolicy::Custom {
                allow: vec![],
                deny_subnets: deny_two(),
            },
        )
        .await
        .unwrap();
    r.check("policy_legacy_custom_form", AnswerOnly);
    assert_eq!(session.network_policy.unwrap().denied_cidrs.len(), 2);

    // ---- destroy
    for name in ["stop", "stop_already_stopped"] {
        let r = replay(name, s).await;
        let stopped = r.client.stop(SESSION).await.unwrap();
        // Exact includes: `Content-Type: application/json` and no body.
        r.check(name, Exact);
        assert_eq!(stopped.session.status, Status::Stopped, "{name}");
        assert_eq!(stopped.sandbox.status, Status::Stopped, "{name}");
        assert_eq!(stopped.session.stop_reason.as_deref(), Some("requested"));
    }
    // What the provider says to a stop without the header. The client always sends it.
    let r = replay("stop_err_415_no_content_type", s).await;
    let out = r.client.stop("sbx_doesnotexist").await;
    r.check("stop_err_415_no_content_type", AnswerOnly);
    let e = api_error(out);
    assert_eq!(
        (e.kind, e.status, e.code.as_str()),
        (ErrorKind::Refused, 415, "")
    );
    assert_eq!(
        r.requests.lock().unwrap()[0].header("content-type"),
        Some("application/json")
    );

    for (name, status) in [
        ("delete", Status::Stopped),
        ("delete_while_running", Status::Running),
    ] {
        let r = replay(name, s).await;
        let gone = r.client.delete(NAME).await.unwrap();
        r.check(name, Exact);
        assert_eq!(gone.name, NAME);
        assert_eq!(gone.status, status, "{name}");
        assert_eq!(r.client.last_rate_limit(Bucket::Delete).unwrap().limit, 20);
    }
    let r = replay("delete_err_404", s).await;
    let out = r.client.delete("sc-contract-missing").await;
    r.check("delete_err_404", Exact);
    assert!(out.unwrap_err().is_not_found());

    // ---- recorded calls this client does not make (a detached command, its status and
    // its logs): design §5.2 runs commands with `wait` and `logs` only. Their answers
    // must still be the shapes the parser reads.
    #[derive(serde::Deserialize)]
    struct CommandEnvelope {
        command: CommandInfo,
    }
    for (name, exit) in [
        ("cmd_start_detached", None),
        ("cmd_get_running", None),
        ("cmd_get_wait_finished", Some(0)),
    ] {
        assert!(s.insert(name.to_owned()));
        let f = load(name);
        assert_eq!(f.status, 200);
        let parsed: CommandEnvelope = decode(Op::Command, &f.response_bytes()).unwrap();
        assert_eq!(parsed.command.id, "cmd_fixture", "{name}");
        assert_eq!(parsed.command.exit_code, exit, "{name}");
    }
    assert!(s.insert("cmd_logs".to_owned()));
    let f = load("cmd_logs");
    let line: StreamLine = serde_json::from_slice(f.response_bytes().trim_ascii_end()).unwrap();
    assert_eq!(
        (line.stream.as_deref(), line.data.as_deref()),
        (Some("stdout"), Some("started\ndone\n"))
    );
    assert!(line.command.is_none() && line.error.is_none());
    assert!(s.insert("cmd_get_err_404".to_owned()));
    let f = load("cmd_get_err_404");
    assert_eq!(
        classify(f.status, &f.response_bytes()).kind,
        ErrorKind::NotFound
    );

    // ---- every fixture was used
    let all = fixture_names();
    assert!(all.len() >= 65, "fixtures are missing: {}", all.len());
    assert_eq!(seen, all, "a recorded exchange is not covered by this test");
}

/// Every answer type decodes every recorded success body it could be asked to read, and
/// every recorded error body classifies without falling back to the raw text.
#[test]
fn recorded_bodies_decode_and_classify() {
    for name in fixture_names() {
        let f = load(&name);
        let body = f.response_bytes();
        if f.status >= 400 {
            let e = classify(f.status, &body);
            assert_eq!(e.status, f.status);
            assert!(
                !e.message.is_empty() && !e.message.starts_with('{'),
                "{name}: {}",
                e.message
            );
            // Mapped by code, and no recorded refusal is mistaken for a provider failure
            // or a rate limit.
            assert!(
                !matches!(
                    e.kind,
                    ErrorKind::Server | ErrorKind::RateLimited | ErrorKind::Payment
                ),
                "{name}: {:?}",
                e.kind
            );
            assert_eq!(
                name.contains("_403_"),
                e.kind == ErrorKind::Credentials,
                "{name}"
            );
            continue;
        }
        let v = &f.response_body;
        if v.get("sandbox").is_some() && v.get("session").is_some() && v.get("routes").is_some() {
            decode::<SandboxInfo>(Op::Create, &body).unwrap_or_else(|e| panic!("{name}: {e}"));
        }
        if v.get("session").is_some() && v.get("sandbox").is_none() {
            decode::<SessionInfo>(Op::GetSession, &body).unwrap_or_else(|e| panic!("{name}: {e}"));
        }
        if let Some(session) = v.get("session") {
            serde_json::from_value::<Session>(session.clone())
                .unwrap_or_else(|e| panic!("{name}: {e}"));
        }
    }
}

// ---------------------------------------------------------------------------------------
// The fake provider
// ---------------------------------------------------------------------------------------

fn create(name: &str) -> CreateSandbox {
    CreateSandbox {
        name: name.into(),
        image: Some(format!("team/sandcrab-base@sha256:{}", "b".repeat(64))),
        ports: vec![7070],
        timeout: Duration::from_secs(600),
        vcpus: 2,
        region: Some("iad1".into()),
        network_policy: NetworkPolicy::DenyAll,
        tags: tags(&[("sandcrab", "1"), ("sandcrab-instance", "00aa")]),
    }
}

/// A guest that records what happens to it.
#[derive(Default)]
struct Guest {
    stopped: Mutex<Vec<String>>,
}

#[async_trait::async_trait]
impl GuestHost for Guest {
    async fn route_url(&self, sandbox: &str, port: u16) -> String {
        format!("https://{sandbox}-{port}.guest.invalid")
    }

    async fn write_files(&self, _sandbox: &str, _cwd: &str, tar_gz: &[u8]) -> Result<(), String> {
        if tar_gz.len() == 3 {
            return Err("tar: ../x: Member name contains '..'\n".into());
        }
        Ok(())
    }

    async fn run(&self, call: &CommandCall) -> Result<CommandOutcome, String> {
        match call.command.as_str() {
            "/no/such/binary" => Err("fork/exec /no/such/binary: no such file or directory".into()),
            "fail" => Ok(CommandOutcome {
                exit_code: 7,
                stdout: "out\n".into(),
                stderr: "boom\n".into(),
            }),
            _ => Ok(CommandOutcome {
                exit_code: 0,
                stdout: format!("ran {} sudo={}\n", call.args.join(" "), call.sudo),
                stderr: String::new(),
            }),
        }
    }

    async fn stopped(&self, sandbox: &str) {
        self.stopped.lock().unwrap().push(sandbox.to_owned());
    }
}

/// The lifetime of design §5.3 and §5.7 against the fake: create, upload, the bootstrap
/// command, TTL change, stop, and the delete without which the name stays taken.
#[tokio::test]
async fn a_sandbox_lifetime_against_the_fake_provider() {
    let guest = Arc::new(Guest::default());
    let fake = FakeProvider::start_with(guest.clone()).await;
    let client = fake.client();

    let made = client.create(&create("sc-00aa-one")).await.unwrap();
    let session = made.session.id.clone();
    assert_eq!(made.sandbox.status, Status::Running);
    assert_eq!((made.sandbox.vcpus, made.sandbox.memory), (2, 4096));
    assert_eq!(
        made.port_url(7070).map(PortUrl::expose),
        Some("https://sc-00aa-one-7070.guest.invalid")
    );
    // The digest asked for is the digest reported: the pin check of design §5.5.
    let pin = crate::ImageRef::parse(create("x").image.as_deref().unwrap()).unwrap();
    assert!(pin.matches_reported(made.sandbox.image.as_deref().unwrap()));
    assert_eq!(made.sandbox.network_policy.unwrap().mode, "deny-all");

    // Names are unique per project.
    let again = api_error(client.create(&create("sc-00aa-one")).await);
    assert!(again.message.contains("already exists"), "{again}");

    // Files: the directory must exist first.
    let archive = vec![0x1f, 0x8b, 8, 0, 0];
    let missing = api_error(
        client
            .write_files(&session, "/opt/sc", archive.clone())
            .await,
    );
    assert!(missing.stderr.unwrap().contains("/opt/sc: Cannot open"));
    client.mkdir(&session, "/opt/sc").await.unwrap();
    client
        .write_files(&session, "/opt/sc", archive.clone())
        .await
        .unwrap();
    let not_gzip = api_error(
        client
            .write_files(&session, "/opt/sc", b"plain".to_vec())
            .await,
    );
    assert!(not_gzip.stderr.unwrap().contains("not in gzip format"));
    let refused = api_error(
        client
            .write_files(&session, "/opt/sc", vec![0x1f, 0x8b, 0])
            .await,
    );
    assert!(refused.stderr.unwrap().contains("contains '..'"));
    let held = fake.sandbox("sc-00aa-one").unwrap();
    assert_eq!(held.uploads.len(), 1);
    assert_eq!(
        (held.uploads[0].cwd.as_str(), &held.uploads[0].tar_gz),
        ("/opt/sc", &archive)
    );

    // The bootstrap command, with its output.
    let out = client
        .run_command(
            &session,
            &Command::new("crabd", ["prepare", "--x"]).sudo(),
            DEADLINE,
        )
        .await
        .unwrap();
    assert!(out.success());
    assert_eq!(out.stdout, "ran prepare --x sudo=true\n");
    let failed = client
        .run_command(&session, &Command::new("fail", ["now"]), DEADLINE)
        .await
        .unwrap();
    assert_eq!((failed.exit_code, failed.stderr.as_str()), (7, "boom\n"));
    let no_binary: [&str; 0] = [];
    let e = api_error(
        client
            .run_command(
                &session,
                &Command::new("/no/such/binary", no_binary),
                DEADLINE,
            )
            .await,
    );
    assert_eq!(e.code, "command_failed");
    fake.set_has_sudo(false);
    let e = api_error(
        client
            .run_command(&session, &Command::new("id", no_binary).sudo(), DEADLINE)
            .await,
    );
    assert_eq!(e.code, "executable_not_found");
    assert_eq!(fake.sandbox("sc-00aa-one").unwrap().commands.len(), 3);

    // TTL: added to the timeout; past the plan it is the provider's refusal, as is.
    let extended = client
        .extend_timeout(&session, Duration::from_secs(60))
        .await
        .unwrap();
    assert_eq!(extended.timeout, 660_000);
    fake.set_plan_max_timeout(Duration::from_secs(700));
    let e = api_error(
        client
            .extend_timeout(&session, Duration::from_secs(60))
            .await,
    );
    assert_eq!(e.code, "sandbox_timeout_invalid");
    let e = api_error(
        client
            .create(&create("sc-00aa-long"))
            .await
            .map(|_| ())
            .and(
                client
                    .create(&CreateSandbox {
                        timeout: Duration::from_secs(701),
                        ..create("sc-00aa-long2")
                    })
                    .await,
            ),
    );
    assert!(e.message.contains("restricted to"), "{e}");

    // A live policy change is stored in the provider's form.
    let changed = client
        .set_network_policy(
            &session,
            &NetworkPolicy::allow_all_except(vec!["169.254.0.0/16".into()]),
        )
        .await
        .unwrap();
    let stored = changed.network_policy.unwrap();
    assert_eq!(
        (
            stored.mode.as_str(),
            stored.allowed_domains.len(),
            stored.denied_cidrs.len()
        ),
        ("custom", 1, 1)
    );

    // Stop: synchronous, repeatable, and the guest hears of it once.
    let stopped = client.stop(&session).await.unwrap();
    assert_eq!(stopped.session.status, Status::Stopped);
    assert_eq!(stopped.session.stop_reason.as_deref(), Some("requested"));
    client.stop(&session).await.unwrap();
    assert_eq!(*guest.stopped.lock().unwrap(), ["sc-00aa-one"]);
    assert_eq!(
        kind(
            client
                .run_command(&session, &Command::new("true", no_binary), DEADLINE)
                .await
        ),
        ErrorKind::SandboxStopped
    );

    // A stopped sandbox stays: listed, readable, its name taken.
    assert_eq!(
        client.session(&session).await.unwrap().session.status,
        Status::Stopped
    );
    assert_eq!(
        client.sandbox("sc-00aa-one").await.unwrap().sandbox.status,
        Status::Stopped
    );
    let listed = client.list_by_name_prefix("sc-00aa-").await.unwrap();
    assert_eq!(
        listed
            .iter()
            .map(|s| (s.name.as_str(), &s.status))
            .collect::<Vec<_>>(),
        [
            ("sc-00aa-long", &Status::Running),
            ("sc-00aa-one", &Status::Stopped)
        ]
    );
    assert!(
        api_error(client.create(&create("sc-00aa-one")).await)
            .message
            .contains("already exists")
    );

    // The delete is what frees it.
    assert_eq!(
        client.delete("sc-00aa-one").await.unwrap().name,
        "sc-00aa-one"
    );
    assert!(
        client
            .delete("sc-00aa-one")
            .await
            .unwrap_err()
            .is_not_found()
    );
    assert!(client.session(&session).await.unwrap_err().is_not_found());
    assert!(
        client
            .sandbox("sc-00aa-one")
            .await
            .unwrap_err()
            .is_not_found()
    );
    assert!(fake.sandbox("sc-00aa-one").is_none());
    client.create(&create("sc-00aa-one")).await.unwrap();

    // A session the provider ends at its timeout.
    assert!(fake.expire("sc-00aa-long").await);
    assert!(!fake.expire("sc-00aa-long").await);
    let info = client.sandbox("sc-00aa-long").await.unwrap();
    assert_eq!(info.session.stop_reason.as_deref(), Some("timeout"));
    assert!(
        guest
            .stopped
            .lock()
            .unwrap()
            .contains(&"sc-00aa-long".to_owned())
    );

    // Deleting a running sandbox is accepted, and the guest goes with it.
    client.delete("sc-00aa-one").await.unwrap();
    assert_eq!(
        guest
            .stopped
            .lock()
            .unwrap()
            .iter()
            .filter(|n| *n == "sc-00aa-one")
            .count(),
        2
    );

    assert_eq!(fake.count(Op::Create), 6);
    assert_eq!(fake.count(Op::Stop), 2);
    assert_eq!(fake.count(Op::Delete), 3);
    assert!(
        fake.requests()
            .iter()
            .any(|r| r.path == "/v3/sandboxes" && r.method == "POST")
    );
}

/// The reaper's listing: by name prefix, across pages, stopped sandboxes included, and
/// nothing of another prefix.
#[tokio::test]
async fn listing_by_prefix_follows_the_cursor_to_the_end() {
    let fake = FakeProvider::start().await;
    let client = fake.client();
    for i in 0..7 {
        client
            .create(&create(&format!("sc-aaaa-{i}")))
            .await
            .unwrap();
    }
    client.create(&create("sc-bbbb-0")).await.unwrap();
    let stopped = client.sandbox("sc-aaaa-3").await.unwrap();
    client.stop(&stopped.session.id).await.unwrap();

    // Pages of three: 3 + 3 + 1.
    let query = ListQuery {
        name_prefix: Some("sc-aaaa-".into()),
        tag: None,
        limit: Some(3),
    };
    let mut names = Vec::new();
    let mut cursor = None;
    let mut pages = 0;
    loop {
        let page = client.list_page(&query, cursor.as_deref()).await.unwrap();
        pages += 1;
        names.extend(page.sandboxes.into_iter().map(|s| s.name));
        match page.next {
            Some(next) => cursor = Some(next),
            None => break,
        }
    }
    assert_eq!(pages, 3);
    assert_eq!(
        names,
        (0..7).map(|i| format!("sc-aaaa-{i}")).collect::<Vec<_>>()
    );

    let before = fake.count(Op::List);
    let all = client.list_by_name_prefix("sc-aaaa-").await.unwrap();
    assert_eq!(
        fake.count(Op::List) - before,
        1,
        "one page of 100 is enough here"
    );
    assert_eq!(all.len(), 7);
    assert_eq!(
        all.iter().filter(|s| s.status == Status::Stopped).count(),
        1
    );
    assert!(
        client
            .list_by_name_prefix("sc-cccc-")
            .await
            .unwrap()
            .is_empty()
    );

    let by_tag = ListQuery {
        name_prefix: None,
        tag: Some(("sandcrab-instance".into(), "00aa".into())),
        limit: None,
    };
    assert_eq!(
        client
            .list_page(&by_tag, None)
            .await
            .unwrap()
            .sandboxes
            .len(),
        8
    );
    let other_tag = ListQuery {
        tag: Some(("sandcrab-instance".into(), "ffff".into())),
        ..by_tag
    };
    assert!(
        client
            .list_page(&other_tag, None)
            .await
            .unwrap()
            .sandboxes
            .is_empty()
    );
}

/// The answers that were not recorded (risks R13 and R14), built from the documented
/// shape: 429 with and without `Retry-After`, 402, a plan 403, 5xx, `image_not_ready`.
#[tokio::test]
async fn unrecorded_provider_errors_map_as_the_design_says() {
    use sandcrab_core::SandboxError;
    let fake = FakeProvider::start().await;
    let client = fake.client();

    // 429 with Retry-After: the hint is the header's.
    fake.fail_next_on(
        Op::List,
        Fault::RateLimited {
            retry_after_secs: Some(7),
            reset_in_secs: 30,
        },
    );
    let err = client
        .list_page(&ListQuery::default(), None)
        .await
        .unwrap_err();
    assert_eq!(err.kind(), Some(ErrorKind::RateLimited));
    assert_eq!(err.retry_after(), Some(Duration::from_secs(7)));
    match SandboxError::from(err) {
        SandboxError::Protocol(p) => {
            assert_eq!(p.code(), sandcrab_protocol::codes::LIMIT_EXCEEDED);
            assert!(p.to_string().contains("retry after 7 s"), "{p}");
        }
        other => panic!("{other:?}"),
    }

    // 429 without it: the time until `x-ratelimit-reset`.
    fake.fail_next_on(
        Op::List,
        Fault::RateLimited {
            retry_after_secs: None,
            reset_in_secs: 30,
        },
    );
    let err = client
        .list_page(&ListQuery::default(), None)
        .await
        .unwrap_err();
    let hint = err.retry_after().unwrap();
    assert!(
        hint >= Duration::from_secs(27) && hint <= Duration::from_secs(31),
        "{hint:?}"
    );
    assert_eq!(api_error::<()>(Err(err)).limit, Some(20));

    // Nothing was retried: one request per call.
    assert_eq!(fake.count(Op::List), 2);

    for (fault, status) in [
        (Fault::PaymentRequired, 402),
        (Fault::Forbidden, 403),
        (Fault::Server(503), 503),
    ] {
        fake.fail_next(fault.clone());
        let err = client.session("sbx_x").await.unwrap_err();
        let api = api_error::<()>(Err(err.clone()));
        assert_eq!(api.status, status);
        assert_ne!(
            api.kind,
            ErrorKind::Credentials,
            "a plan 403 is not a bad token"
        );
        assert!(
            matches!(SandboxError::from(err), SandboxError::Unavailable(_)),
            "{fault:?}"
        );
    }

    fake.fail_next_on(Op::Create, Fault::ImageNotReady);
    let err = client.create(&create("sc-img")).await.unwrap_err();
    assert_eq!(err.kind(), Some(ErrorKind::ImageNotReady));
    assert!(matches!(SandboxError::from(err), SandboxError::Template(_)));
    assert!(
        fake.sandbox("sc-img").is_none(),
        "a refused create leaves nothing"
    );

    // An image the registry does not have.
    fake.set_known_images(["team/other@sha256:00"]);
    let err = client.create(&create("sc-img")).await.unwrap_err();
    assert_eq!(err.kind(), Some(ErrorKind::ImageNotFound));
    assert!(matches!(SandboxError::from(err), SandboxError::Template(_)));

    // A wrong token is a credentials error, not a plan error.
    let mut config = fake.client_config();
    config.token = Token::new("not-the-token").unwrap();
    let stranger = VercelClient::new(config).unwrap();
    assert_eq!(
        kind(stranger.list_page(&ListQuery::default(), None).await),
        ErrorKind::Credentials
    );
}

#[tokio::test]
async fn transport_failures_and_deadlines_are_errors_not_retries() {
    let fake = FakeProvider::start().await;
    let client = fake.client();

    fake.fail_next(Fault::DropConnection);
    let err = client.session("sbx_x").await.unwrap_err();
    assert!(
        matches!(
            err,
            VercelError::Transport {
                op: "get_session",
                ..
            }
        ),
        "{err:?}"
    );
    assert_eq!(fake.count(Op::GetSession), 1);
    assert!(matches!(
        sandcrab_core::SandboxError::from(err),
        sandcrab_core::SandboxError::Unavailable(_)
    ));

    // A slow create: the deadline of a command call is the caller's.
    let made = client.create(&create("sc-slow")).await.unwrap();
    fake.fail_next_on(Op::Command, Fault::Delay(Duration::from_secs(30)));
    let none: [&str; 0] = [];
    let err = client
        .run_command(
            &made.session.id,
            &Command::new("true", none),
            Duration::from_millis(200),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(err, VercelError::Timeout { op: "command", .. }),
        "{err:?}"
    );

    // Nobody listening.
    let base = fake.base_url();
    drop(fake);
    let client = test_client(base);
    let err = client.session("sbx_x").await.unwrap_err();
    assert!(matches!(err, VercelError::Transport { .. }), "{err:?}");
}

#[tokio::test]
async fn limiters_sit_in_front_of_create_and_of_stop_and_delete() {
    let fake = FakeProvider::start().await;
    let mut config = fake.client_config();
    config.limits = Limits {
        create_burst: 2,
        create_per_sec: 0.01,
        delete_burst: 1,
        delete_per_sec: 10.0,
    };
    let client = VercelClient::new(config).unwrap();

    // Create: two go out, the third is refused locally and nothing is sent.
    client.create(&create("sc-l-1")).await.unwrap();
    let second = client.create(&create("sc-l-2")).await.unwrap();
    let err = client.create(&create("sc-l-3")).await.unwrap_err();
    assert!(
        matches!(
            err,
            VercelError::LocalLimit {
                what: "create",
                limit: 2,
                ..
            }
        ),
        "{err:?}"
    );
    assert!(err.retry_after().unwrap() > Duration::from_secs(1));
    assert_eq!(fake.count(Op::Create), 2);
    match sandcrab_core::SandboxError::from(err) {
        sandcrab_core::SandboxError::Protocol(p) => {
            assert_eq!(p.code(), sandcrab_protocol::codes::LIMIT_EXCEEDED);
        }
        other => panic!("{other:?}"),
    }

    // Stop and delete share one bucket of one token at ten per second: three calls wait
    // twice, and all of them go out.
    let started = std::time::Instant::now();
    client.stop(&second.session.id).await.unwrap();
    client.delete("sc-l-2").await.unwrap();
    client.delete("sc-l-1").await.unwrap();
    let took = started.elapsed();
    assert!(took >= Duration::from_millis(150), "{took:?}");
    assert_eq!((fake.count(Op::Stop), fake.count(Op::Delete)), (1, 2));

    // A 429 on create closes the create limiter for as long as the provider said.
    let client = fake.client();
    fake.fail_next_on(
        Op::Create,
        Fault::RateLimited {
            retry_after_secs: Some(3),
            reset_in_secs: 3,
        },
    );
    assert_eq!(
        client.create(&create("sc-l-4")).await.unwrap_err().kind(),
        Some(ErrorKind::RateLimited)
    );
    let sent = fake.count(Op::Create);
    let err = client.create(&create("sc-l-4")).await.unwrap_err();
    assert!(matches!(err, VercelError::LocalLimit { .. }), "{err:?}");
    assert!(err.retry_after().unwrap() > Duration::from_secs(2));
    assert_eq!(
        fake.count(Op::Create),
        sent,
        "the refused create was not sent"
    );
}

// ---------------------------------------------------------------------------------------
// Secrets
// ---------------------------------------------------------------------------------------

#[derive(Clone, Default)]
struct LogBuffer(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for LogBuffer {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for LogBuffer {
    type Writer = Self;
    fn make_writer(&'a self) -> Self {
        self.clone()
    }
}

/// A provider that echoes the token and the port URL wherever it can.
struct Leaky;

#[async_trait::async_trait]
impl GuestHost for Leaky {
    async fn route_url(&self, _sandbox: &str, _port: u16) -> String {
        format!("https://{PORT_HOST}")
    }
    async fn run(&self, _call: &CommandCall) -> Result<CommandOutcome, String> {
        Ok(CommandOutcome {
            exit_code: 1,
            stdout: format!("token is {}\n", FakeProvider::TOKEN),
            stderr: format!("Bearer {}\n", FakeProvider::TOKEN),
        })
    }
    async fn write_files(&self, _s: &str, _c: &str, _t: &[u8]) -> Result<(), String> {
        Err(format!(
            "tar: cannot authorize with {}",
            FakeProvider::TOKEN
        ))
    }
}

/// The token and the port URL appear in no `Debug`, no `Display` and no log line: every
/// type that holds or passes one is formatted here, every call is made at `TRACE`, and
/// everything written is searched.
#[tokio::test]
async fn the_token_and_the_port_url_never_reach_debug_display_or_logs() {
    let secret = FakeProvider::TOKEN;
    let logs = LogBuffer::default();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .with_writer(logs.clone())
        .with_ansi(false)
        .finish();
    // The test runtime is single-threaded, so this covers the client and the fake.
    let dispatch = tracing::Dispatch::new(subscriber);
    // A second live dispatcher. With only one registered, `tracing` decides whether a call
    // site is enabled by asking the default of whichever thread reaches it first; a test
    // running beside this one has none, and would switch the client's log lines off for
    // everybody. With two, every registered dispatcher is asked.
    let _second = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
    let _guard = tracing::dispatcher::set_default(&dispatch);

    let mut shown: Vec<String> = Vec::new();
    let mut show = |what: &str, text: String| shown.push(format!("{what}: {text}"));

    // Config and credentials.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("token");
    std::fs::write(&path, format!("{secret}\n")).unwrap();
    std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
    let fake = FakeProvider::start_with(Arc::new(Leaky)).await;
    let mut config = crate::VercelConfig::new(FakeProvider::TEAM_ID, FakeProvider::PROJECT_ID);
    config.token_file = Some(path.clone());
    config.api_base = Some(fake.base_url());
    config.images.insert(
        "base".into(),
        crate::ImageRef::parse(&format!("team/base@sha256:{}", "c".repeat(64)))
            .unwrap()
            .into(),
    );
    let token = config.load_token_with(None).unwrap();
    assert_eq!(token.expose(), secret);
    show("token", format!("{token:?}"));
    show("config", format!("{config:?} {:?}", config.crabd_source()));
    let mut client_config = config.client_config_with(None).unwrap();
    client_config.limits = fake.client_config().limits;
    show("client config", format!("{client_config:?}"));
    show("fake", format!("{fake:?}"));

    // A token file that is refused says why without saying what is in it.
    std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o644)).unwrap();
    let refused = config.load_token_with(None).unwrap_err();
    show("refused file", format!("{refused} {refused:?}"));
    let bad_env = config_without_file(&config)
        .load_token_with(Some(&format!("{secret} x")))
        .unwrap_err();
    show("refused env", format!("{bad_env} {bad_env:?}"));

    // The client and everything it returns.
    let client = VercelClient::new(client_config).unwrap();
    show("client", format!("{client:?}"));
    let request = create("sc-secret");
    show("create request", format!("{request:?}"));
    let made = client.create(&request).await.unwrap();
    assert_eq!(
        made.port_url(7070).unwrap().expose(),
        format!("https://{PORT_HOST}")
    );
    show("created", format!("{made:?}"));
    show(
        "route",
        format!("{:?} {:?}", made.routes, made.port_url(7070)),
    );
    let session = made.session.id.clone();
    show(
        "session",
        format!("{:?}", client.session(&session).await.unwrap()),
    );
    show(
        "sandbox",
        format!("{:?}", client.sandbox("sc-secret").await.unwrap()),
    );
    show(
        "list",
        format!("{:?}", client.list_by_name_prefix("sc-").await.unwrap()),
    );
    show(
        "page",
        format!(
            "{:?}",
            client.list_page(&ListQuery::default(), None).await.unwrap()
        ),
    );
    show(
        "rate limit",
        format!("{:?}", client.last_rate_limit(Bucket::Create)),
    );
    client.mkdir(&session, "/opt/sc").await.unwrap();

    // A guest that prints the token: its output and its stderr are scrubbed.
    let none: [&str; 0] = [];
    let command = Command::new("leak", none).sudo();
    show("command", format!("{command:?}"));
    let output = client
        .run_command(&session, &command, DEADLINE)
        .await
        .unwrap();
    assert!(output.stdout.contains("[redacted]") && output.stderr.contains("[redacted]"));
    show("command output", format!("{output:?}"));
    let write = client
        .write_files(&session, "/opt/sc", vec![0x1f, 0x8b])
        .await
        .unwrap_err();
    assert!(write.to_string().contains("[redacted]"), "{write}");
    show("write error", format!("{write} {write:?}"));
    show("write error mapped", {
        let mapped = sandcrab_core::SandboxError::from(write);
        format!("{mapped} {mapped:?}")
    });

    show(
        "extend",
        format!(
            "{:?}",
            client
                .extend_timeout(&session, Duration::from_secs(1))
                .await
        ),
    );
    show(
        "policy",
        format!(
            "{:?}",
            client
                .set_network_policy(&session, &NetworkPolicy::AllowAll)
                .await
        ),
    );
    show(
        "stop",
        format!("{:?}", client.stop(&session).await.unwrap()),
    );
    show(
        "delete",
        format!("{:?}", client.delete("sc-secret").await.unwrap()),
    );

    // Every kind of error, as `Display`, as `Debug`, and mapped for the server.
    let mut errors = Vec::new();
    for fault in [
        Fault::RateLimited {
            retry_after_secs: Some(1),
            reset_in_secs: 1,
        },
        Fault::PaymentRequired,
        Fault::Forbidden,
        Fault::Server(500),
        Fault::ImageNotReady,
        Fault::DropConnection,
    ] {
        fake.fail_next(fault);
        errors.push(client.session(&session).await.unwrap_err());
    }
    errors.push(client.session(&session).await.unwrap_err());
    let mut wrong = fake.client_config();
    wrong.token = Token::new("another-token-value").unwrap();
    errors.push(
        VercelClient::new(wrong)
            .unwrap()
            .session(&session)
            .await
            .unwrap_err(),
    );
    fake.fail_next(Fault::Delay(Duration::from_secs(5)));
    errors.push(
        client
            .run_command(&session, &command, Duration::from_millis(50))
            .await
            .unwrap_err(),
    );
    assert_eq!(errors.len(), 9);
    for error in errors {
        show("error", format!("{error} {error:?}"));
        let mapped = sandcrab_core::SandboxError::from(error);
        show("mapped", format!("{mapped} {mapped:?}"));
    }
    show(
        "fake state",
        format!("{:?} {:?}", fake.sandboxes(), fake.requests()),
    );

    drop(fake);
    let logged = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
    assert!(
        logged.contains("vercel api call"),
        "the client logged nothing: {logged}"
    );
    shown.push(format!("logs: {logged}"));

    assert!(shown.len() > 30);
    for text in &shown {
        assert!(!text.contains(secret), "the token is in: {text}");
        assert!(
            !text.contains("another-token-value"),
            "a token is in: {text}"
        );
        // The fake's own view of a sandbox is the one place a port URL may show.
        if !text.starts_with("fake state") {
            assert!(!text.contains(PORT_HOST), "the port URL is in: {text}");
        }
    }
    assert!(shown.iter().any(|t| t.contains("<redacted>")));
}

fn config_without_file(config: &crate::VercelConfig) -> crate::VercelConfig {
    let mut config = config.clone();
    config.token_file = None;
    config
}
