//! The sign-in, refresh and sign-out against a fake issuer on loopback, with the key sets of
//! the live run (`tests/fixtures/siwc`).

use std::collections::HashMap;

use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::*;
use crate::llm::token_file::tests::{jwt_with, mode, set_mode};

const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/siwc");

pub(crate) fn fixture(name: &str) -> Value {
    let text = std::fs::read_to_string(format!("{FIXTURES}/{name}")).unwrap();
    serde_json::from_str(&text).unwrap()
}

pub(crate) const ISSUED: &str = "oaiapp_fixture_client";
pub(crate) const REFRESH_OLD: &str = "rt-siwc-old-0123456789";
pub(crate) const REFRESH_NEW: &str = "rt-siwc-new-9876543210";
/// The account in the ID token of [`token_answer`].
pub(crate) const SIGNED_IN_EMAIL: &str = "dev@example.com";

/// One request the fake issuer received.
#[derive(Debug, Clone)]
pub(crate) struct Seen {
    pub method: String,
    pub path: String,
    pub content_type: String,
    pub form: HashMap<String, String>,
}

/// A fake issuer on loopback: each connection gets the next `(status, body)`.
pub(crate) struct FakeIssuer {
    listener: tokio::net::TcpListener,
    pub issuer: Issuer,
}

impl FakeIssuer {
    pub(crate) async fn bind() -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let issuer = Issuer::new(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
        Self { listener, issuer }
    }

    pub(crate) fn serve(self, answers: Vec<(u16, String)>) -> tokio::task::JoinHandle<Vec<Seen>> {
        let listener = self.listener;
        tokio::spawn(async move {
            let mut seen = Vec::new();
            for (status, body) in answers {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = Vec::new();
                let (head, req_body) = loop {
                    let mut chunk = [0u8; 4096];
                    let n = sock.read(&mut chunk).await.unwrap();
                    assert!(n > 0, "request cut short");
                    buf.extend_from_slice(&chunk[..n]);
                    let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") else {
                        continue;
                    };
                    let head = String::from_utf8_lossy(&buf[..end]).to_string();
                    let len: usize = head
                        .lines()
                        .find_map(|l| {
                            l.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .map(|v| v.trim().parse().unwrap())
                        })
                        .unwrap_or(0);
                    if buf.len() >= end + 4 + len {
                        break (head, buf[end + 4..end + 4 + len].to_vec());
                    }
                };
                let mut line = head.lines().next().unwrap().split(' ');
                let method = line.next().unwrap().to_owned();
                let path = line.next().unwrap().to_owned();
                let content_type = head
                    .lines()
                    .find_map(|l| {
                        let l = l.to_ascii_lowercase();
                        l.strip_prefix("content-type:").map(|v| v.trim().to_owned())
                    })
                    .unwrap_or_default();
                let form = reqwest::Url::parse(&format!(
                    "http://x/?{}",
                    String::from_utf8_lossy(&req_body)
                ))
                .unwrap()
                .query_pairs()
                .into_owned()
                .collect();
                seen.push(Seen {
                    method,
                    path,
                    content_type,
                    form,
                });
                let out = format!(
                    "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: \
                     {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                sock.write_all(out.as_bytes()).await.unwrap();
                sock.shutdown().await.unwrap();
            }
            seen
        })
    }
}

/// The fixture's token answer with JWT-shaped tokens (the fixture holds placeholders).
pub(crate) fn token_answer(
    fixture_name: &str,
    issuer: &Issuer,
    nonce: &str,
    access: &str,
    refresh: &str,
) -> String {
    let mut v = fixture(fixture_name);
    let m = v.as_object_mut().unwrap();
    m.remove("_source");
    m["access_token"] = json!(access);
    m["refresh_token"] = json!(refresh);
    m["id_token"] = json!(jwt_with(
        &json!({"iss": issuer.as_str(), "aud": ISSUED, "nonce": nonce,
                "exp": Utc::now().timestamp() + 3600, "sub": "fixture",
                "email": SIGNED_IN_EMAIL}),
        "id"
    ));
    v.to_string()
}

/// A stored sign-in that expires at `expires_at`.
pub(crate) fn write_signed_in(
    dir: &Path,
    issuer: &Issuer,
    access: &str,
    refresh: &str,
    expires_at: i64,
) -> PathBuf {
    let file = file_in(dir);
    let doc = Doc {
        version: FILE_VERSION,
        issuer: issuer.as_str().to_owned(),
        client_id: ISSUED.to_owned(),
        access_token: access.to_owned(),
        refresh_token: refresh.to_owned(),
        id_token: None,
        expires_at,
        scope: Some(SCOPE.to_owned()),
        signed_in_at: Utc::now(),
        refreshed_at: None,
    };
    write_doc(&file, &doc).unwrap();
    file
}

pub(crate) fn read_json(file: &Path) -> Value {
    serde_json::from_slice(&std::fs::read(file).unwrap()).unwrap()
}

fn query(url: &str) -> HashMap<String, String> {
    reqwest::Url::parse(url)
        .unwrap()
        .query_pairs()
        .into_owned()
        .collect()
}

fn browser() -> reqwest::Client {
    reqwest::Client::builder().no_proxy().build().unwrap()
}

#[tokio::test]
async fn the_authorize_url_registers_crab_with_pkce() {
    let dir = tempfile::tempdir().unwrap();
    let issuer = Issuer::openai();
    let p = start(&issuer, dir.path()).await.unwrap();
    assert!(
        p.url()
            .starts_with("https://auth.openai.com/api/accounts/authorize?"),
        "{}",
        p.url()
    );
    let q = query(p.url());
    assert_eq!(q["client_id"], "dynamic_agent_client");
    assert_eq!(q["agent_name_hint"], "crab");
    assert_eq!(q["response_type"], "code");
    assert_eq!(q["resource"], "https://api.openai.com/v1");
    assert_eq!(
        q["scope"],
        "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct"
    );
    assert_eq!(q["code_challenge_method"], "S256");
    assert_eq!(q["code_challenge"], pkce_challenge(&p.verifier));
    assert!(p.verifier.len() >= 43, "RFC 7636: 43 to 128 characters");
    assert_eq!(q["state"], p.state);
    assert_eq!(q["nonce"], p.nonce);
    assert_ne!(p.state, p.nonce);
    let redirect = &q["redirect_uri"];
    assert!(
        redirect.starts_with("http://127.0.0.1:") && redirect.ends_with("/auth/callback"),
        "{redirect}"
    );
    assert_eq!(redirect, p.redirect_uri());
    let host = &q["ext_agent_host_id"];
    assert!(host.starts_with("urn:uuid:"), "{host}");
    uuid::Uuid::parse_str(host.strip_prefix("urn:uuid:").unwrap()).unwrap();

    // The host id is stable for the install; state, nonce and verifier are not.
    let again = start(&issuer, dir.path()).await.unwrap();
    let q2 = query(again.url());
    assert_eq!(&q2["ext_agent_host_id"], host);
    assert_ne!(q2["state"], q["state"]);
    assert_ne!(again.verifier, p.verifier);
    #[cfg(unix)]
    assert_eq!(mode(&dir.path().join(HOST_ID_FILE)), 0o600);
}

#[tokio::test]
async fn sign_in_takes_one_callback_with_the_right_state_and_stores_the_tokens() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeIssuer::bind().await;
    let issuer = fake.issuer.clone();
    let p = start(&issuer, dir.path()).await.unwrap();
    let (state, nonce, verifier) = (p.state.clone(), p.nonce.clone(), p.verifier.clone());
    let redirect = p.redirect_uri().to_owned();
    let served = fake.serve(vec![(
        200,
        token_answer(
            "token-response.json",
            &issuer,
            &nonce,
            "at-siwc-1",
            REFRESH_OLD,
        ),
    )]);
    let file = file_in(dir.path());
    let waiting = {
        let file = file.clone();
        tokio::spawn(async move { p.finish(&file, Duration::from_secs(30)).await })
    };

    let b = browser();
    let base = redirect.strip_suffix(CALLBACK_PATH).unwrap().to_owned();
    // Another path: 404, still waiting.
    let r = b.get(format!("{base}/favicon.ico")).send().await.unwrap();
    assert_eq!(r.status().as_u16(), 404);
    // The wrong state: 400, still waiting.
    let r = b
        .get(format!("{redirect}?code=c&state=forged&client_id={ISSUED}"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status().as_u16(), 400);
    assert!(!waiting.is_finished());

    // The callback, with the live run's parameters.
    let cb = fixture("callback-query.json");
    let url = reqwest::Url::parse_with_params(
        &redirect,
        [
            ("code", "code-fixture"),
            ("state", state.as_str()),
            ("client_id", ISSUED),
            ("iss", issuer.as_str()),
            ("scope", cb["scope"].as_str().unwrap()),
        ],
    )
    .unwrap();
    let r = b.get(url.clone()).send().await.unwrap();
    assert_eq!(r.status().as_u16(), 200);
    assert!(r.text().await.unwrap().contains("Signed in"));
    let signed = waiting.await.unwrap().unwrap();
    assert_eq!(signed.file, file);
    assert_eq!(signed.email.as_deref(), Some(SIGNED_IN_EMAIL));
    assert!(!format!("{signed:?}").contains(SIGNED_IN_EMAIL));

    // The exchange: form-encoded, the issued client id, the PKCE verifier, the resource.
    let seen = served.await.unwrap();
    assert_eq!(seen.len(), 1);
    let s = &seen[0];
    assert_eq!(
        (s.method.as_str(), s.path.as_str()),
        ("POST", "/api/accounts/oauth/token")
    );
    assert_eq!(s.content_type, "application/x-www-form-urlencoded");
    assert_eq!(s.form["grant_type"], "authorization_code");
    assert_eq!(s.form["client_id"], ISSUED);
    assert_eq!(s.form["code"], "code-fixture");
    assert_eq!(s.form["code_verifier"], verifier);
    assert_eq!(s.form["redirect_uri"], redirect);
    assert_eq!(s.form["resource"], RESOURCE);

    // Stored private, with the issued client id.
    #[cfg(unix)]
    assert_eq!(mode(&file), 0o600);
    let doc = read_json(&file);
    assert_eq!(doc["client_id"], ISSUED);
    assert_eq!(doc["access_token"], "at-siwc-1");
    assert_eq!(doc["refresh_token"], REFRESH_OLD);
    assert_eq!(doc["issuer"], issuer.as_str());
    let left = doc["expires_at"].as_i64().unwrap() - Utc::now().timestamp();
    assert!((3500..=3600).contains(&left), "{left}");

    // The listener is closed: a second callback finds nothing.
    assert!(b.get(url).send().await.is_err());
}

/// Connections that send nothing (a browser's preconnect, an idle local client) do not hold
/// up the callback.
#[tokio::test]
async fn idle_connections_do_not_hold_up_the_callback() {
    let dir = tempfile::tempdir().unwrap();
    let p = start(&Issuer::openai(), dir.path()).await.unwrap();
    let (state, redirect) = (p.state.clone(), p.redirect_uri().to_owned());
    let addr = redirect
        .strip_prefix("http://")
        .and_then(|r| r.strip_suffix(CALLBACK_PATH))
        .unwrap()
        .to_owned();
    let file = file_in(dir.path());
    let waiting = {
        let file = file.clone();
        tokio::spawn(async move { p.finish(&file, Duration::from_secs(60)).await })
    };
    let mut idle = Vec::new();
    for _ in 0..3 {
        idle.push(tokio::net::TcpStream::connect(&addr).await.unwrap());
    }
    // A declined sign-in ends without a token request: enough to see the callback taken.
    let url = reqwest::Url::parse_with_params(
        &redirect,
        [("state", state.as_str()), ("error", "access_denied")],
    )
    .unwrap();
    let started = std::time::Instant::now();
    let r = tokio::time::timeout(Duration::from_secs(5), browser().get(url).send())
        .await
        .expect("the callback waited behind the idle connections")
        .unwrap();
    assert_eq!(r.status().as_u16(), 400);
    let e = waiting.await.unwrap().unwrap_err().to_string();
    assert!(e.contains("access_denied"), "{e}");
    assert!(
        started.elapsed() < CONNECTION_TIMEOUT,
        "{:?}",
        started.elapsed()
    );
    // The idle connections are closed with the listener.
    for mut s in idle {
        let mut buf = [0u8; 1];
        let n = tokio::time::timeout(Duration::from_secs(5), s.read(&mut buf))
            .await
            .unwrap()
            .unwrap_or(0);
        assert_eq!(n, 0);
    }
}

#[tokio::test]
async fn a_sign_in_without_callback_times_out() {
    let dir = tempfile::tempdir().unwrap();
    let p = start(&Issuer::openai(), dir.path()).await.unwrap();
    let redirect = p.redirect_uri().to_owned();
    let e = p
        .finish(&file_in(dir.path()), Duration::from_millis(200))
        .await
        .unwrap_err();
    assert!(e.to_string().contains("timed out"), "{e}");
    assert!(!file_in(dir.path()).exists());
    assert!(browser().get(redirect).send().await.is_err(), "closed");
}

/// What the callback or the token answer may not be: each is refused, nothing is stored.
#[tokio::test]
async fn a_callback_or_answer_that_does_not_match_is_refused() {
    enum Bad {
        Error,
        Issuer,
        Nonce,
        NoPlanScope,
    }
    for bad in [Bad::Error, Bad::Issuer, Bad::Nonce, Bad::NoPlanScope] {
        let dir = tempfile::tempdir().unwrap();
        let fake = FakeIssuer::bind().await;
        let issuer = fake.issuer.clone();
        let p = start(&issuer, dir.path()).await.unwrap();
        let (state, nonce) = (p.state.clone(), p.nonce.clone());
        let redirect = p.redirect_uri().to_owned();
        let answer = match bad {
            Bad::Nonce => token_answer("token-response.json", &issuer, "other", "at", "rt"),
            Bad::NoPlanScope => {
                let mut v: Value = serde_json::from_str(&token_answer(
                    "token-response.json",
                    &issuer,
                    &nonce,
                    "at",
                    "rt",
                ))
                .unwrap();
                v["scope"] = json!("openid profile email offline_access");
                v.to_string()
            }
            _ => String::new(),
        };
        let served = (!answer.is_empty()).then(|| fake.serve(vec![(200, answer)]));
        let file = file_in(dir.path());
        let waiting = {
            let file = file.clone();
            tokio::spawn(async move { p.finish(&file, Duration::from_secs(30)).await })
        };
        let mut params = vec![
            ("state", state.as_str()),
            ("code", "c"),
            ("client_id", ISSUED),
        ];
        match bad {
            Bad::Error => params.push(("error", "access_denied")),
            Bad::Issuer => params.push(("iss", "https://evil.example")),
            _ => {}
        }
        let url = reqwest::Url::parse_with_params(&redirect, params).unwrap();
        let r = browser().get(url).send().await.unwrap();
        assert_eq!(r.status().as_u16(), 400);
        let e = waiting.await.unwrap().unwrap_err().to_string();
        let want = match bad {
            Bad::Error => "access_denied",
            Bad::Issuer => "another issuer",
            Bad::Nonce => "nonce",
            Bad::NoPlanScope => PLAN_SCOPE,
        };
        assert!(e.contains(want), "{e}");
        assert!(!file.exists());
        if let Some(s) = served {
            s.await.unwrap();
        }
    }
}

#[tokio::test]
async fn a_token_near_expiry_is_refreshed_and_the_rotation_stored() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeIssuer::bind().await;
    let issuer = fake.issuer.clone();
    let soon = Utc::now().timestamp() + 120; // inside the five-minute window
    let file = write_signed_in(dir.path(), &issuer, "at-old", REFRESH_OLD, soon);
    let served = fake.serve(vec![(
        200,
        token_answer("refresh-response.json", &issuer, "n", "at-new", REFRESH_NEW),
    )]);
    let auth = SiwcAuth::new(&file, issuer.clone()).unwrap();
    assert_eq!(auth.token().await.unwrap().expose(), "at-new");
    // Fresh now: no second refresh.
    assert_eq!(auth.token().await.unwrap().expose(), "at-new");

    let seen = served.await.unwrap();
    assert_eq!(seen.len(), 1);
    let s = &seen[0];
    assert_eq!(s.path, "/api/accounts/oauth/token");
    assert_eq!(s.content_type, "application/x-www-form-urlencoded");
    assert_eq!(s.form["grant_type"], "refresh_token");
    assert_eq!(s.form["client_id"], ISSUED);
    assert_eq!(s.form["refresh_token"], REFRESH_OLD);
    assert_eq!(s.form["resource"], RESOURCE);

    let doc = read_json(&file);
    assert_eq!(
        doc["refresh_token"], REFRESH_NEW,
        "the rotated token is stored"
    );
    assert_eq!(doc["access_token"], "at-new");
    assert!(doc["refreshed_at"].is_string());
    #[cfg(unix)]
    assert_eq!(mode(&file), 0o600);
}

/// Another process refreshed after this one read the file, and its tokens are near expiry
/// too: the refresh starts from the newer refresh token, never from the rotated one.
#[tokio::test]
async fn a_refresh_after_another_process_rotated_starts_from_the_file() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeIssuer::bind().await;
    let issuer = fake.issuer.clone();
    let soon = Utc::now().timestamp() + 120;
    // What this process read before the other one refreshed.
    let file = write_signed_in(dir.path(), &issuer, "at-stale", "rt-rotated-away", soon);
    let read = read_doc(&file).unwrap().unwrap();
    // What the other process stored: newer, and also inside the expiry window.
    write_signed_in(dir.path(), &issuer, "at-old", REFRESH_OLD, soon);
    let served = fake.serve(vec![(
        200,
        token_answer("refresh-response.json", &issuer, "n", "at-new", REFRESH_NEW),
    )]);
    let auth = SiwcAuth::new(&file, issuer).unwrap();
    let mut st = State::default();
    let new = auth.refresh(&mut st, read, false).await.unwrap();
    assert_eq!(new.access_token, "at-new");
    let seen = served.await.unwrap();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].form["refresh_token"], REFRESH_OLD);
    assert_eq!(read_json(&file)["refresh_token"], REFRESH_NEW);
}

#[tokio::test]
async fn a_fresh_token_is_used_as_is() {
    let dir = tempfile::tempdir().unwrap();
    let issuer = Issuer::new("http://127.0.0.1:9").unwrap();
    let file = write_signed_in(
        dir.path(),
        &issuer,
        "at-fresh",
        REFRESH_OLD,
        Utc::now().timestamp() + 3000,
    );
    let auth = SiwcAuth::new(&file, issuer).unwrap();
    assert_eq!(auth.token().await.unwrap().expose(), "at-fresh");
    assert_eq!(
        auth.headers(),
        [("originator".to_owned(), "crab".to_owned())]
    );
}

#[tokio::test]
async fn a_rejected_token_is_refreshed_once() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeIssuer::bind().await;
    let issuer = fake.issuer.clone();
    let file = write_signed_in(
        dir.path(),
        &issuer,
        "at-old",
        REFRESH_OLD,
        Utc::now().timestamp() + 3000,
    );
    let served = fake.serve(vec![(
        200,
        token_answer("refresh-response.json", &issuer, "n", "at-new", REFRESH_NEW),
    )]);
    let auth = SiwcAuth::new(&file, issuer).unwrap();
    let old = auth.token().await.unwrap();
    assert!(auth.renew_rejected(&old).await.unwrap());
    assert_eq!(auth.token().await.unwrap().expose(), "at-new");
    // The new token rejected too: nothing to retry with after one more refresh is refused.
    assert_eq!(served.await.unwrap().len(), 1);
    assert_eq!(read_json(&file)["refresh_token"], REFRESH_NEW);
}

#[tokio::test]
async fn a_refused_refresh_says_to_sign_in_again_without_a_token() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeIssuer::bind().await;
    let issuer = fake.issuer.clone();
    let file = write_signed_in(dir.path(), &issuer, "at-old", REFRESH_OLD, 0);
    let served = fake.serve(vec![(
        400,
        json!({"error": "invalid_grant", "error_description": format!("bad {REFRESH_OLD}")})
            .to_string(),
    )]);
    let auth = SiwcAuth::new(&file, issuer).unwrap();
    let e = auth.token().await.unwrap_err();
    let shown = format!("{e} {e:?}");
    assert!(shown.contains("invalid_grant"), "{shown}");
    assert!(shown.contains("crab login chatgpt"), "{shown}");
    assert!(
        !shown.contains(REFRESH_OLD) && !shown.contains("at-old"),
        "{shown}"
    );
    assert!(!e.is_retryable());
    served.await.unwrap();

    // A server failure is retryable.
    let fake = FakeIssuer::bind().await;
    let issuer = fake.issuer.clone();
    let file = write_signed_in(dir.path(), &issuer, "at-old", REFRESH_OLD, 0);
    let served = fake.serve(vec![(503, "{}".into())]);
    let e = SiwcAuth::new(&file, issuer)
        .unwrap()
        .token()
        .await
        .unwrap_err();
    assert!(e.is_retryable(), "{e}");
    served.await.unwrap();
}

#[tokio::test]
async fn missing_or_open_sign_in_files_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    let issuer = Issuer::new("http://127.0.0.1:9").unwrap();
    let auth = SiwcAuth::new(file_in(dir.path()), issuer.clone()).unwrap();
    let e = auth.token().await.unwrap_err().to_string();
    assert!(e.contains("crab login chatgpt"), "{e}");

    let file = write_signed_in(dir.path(), &issuer, "at-x", REFRESH_OLD, i64::MAX / 2);
    #[cfg(unix)]
    {
        set_mode(&file, 0o644);
        let e = auth.token().await.unwrap_err().to_string();
        assert!(e.contains("chmod 600"), "{e}");
        assert!(!e.contains("at-x"));
    }
    let dbg = format!("{auth:?}");
    assert!(!dbg.contains("at-x") && !dbg.contains(REFRESH_OLD), "{dbg}");
}

#[tokio::test]
async fn sign_out_revokes_the_refresh_token_and_deletes_the_file() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeIssuer::bind().await;
    let issuer = fake.issuer.clone();
    let file = write_signed_in(dir.path(), &issuer, "at", REFRESH_OLD, 0);
    let discovery = json!({
        "issuer": issuer.as_str(),
        "revocation_endpoint": format!("{}/oauth/revoke", issuer.as_str()),
    })
    .to_string();
    let served = fake.serve(vec![(200, discovery), (200, String::new())]);
    assert_eq!(sign_out(&issuer, &file).await.unwrap(), SignOut::Revoked);
    assert!(!file.exists());
    let seen = served.await.unwrap();
    assert_eq!(
        (seen[0].method.as_str(), seen[0].path.as_str()),
        ("GET", "/.well-known/openid-configuration")
    );
    assert_eq!(
        (seen[1].method.as_str(), seen[1].path.as_str()),
        ("POST", "/oauth/revoke")
    );
    assert_eq!(seen[1].form["token"], REFRESH_OLD);
    assert_eq!(seen[1].form["token_type_hint"], "refresh_token");
    assert_eq!(seen[1].form["client_id"], ISSUED);
    assert_eq!(
        sign_out(&issuer, &file).await.unwrap(),
        SignOut::NotSignedIn
    );

    // A revocation endpoint elsewhere is not given the token; the file goes anyway.
    let fake = FakeIssuer::bind().await;
    let issuer = fake.issuer.clone();
    let file = write_signed_in(dir.path(), &issuer, "at", REFRESH_OLD, 0);
    let served = fake.serve(vec![(
        200,
        json!({"revocation_endpoint": "https://elsewhere.example/revoke"}).to_string(),
    )]);
    match sign_out(&issuer, &file).await.unwrap() {
        SignOut::NotRevoked(why) => assert!(why.contains("origin"), "{why}"),
        other => panic!("{other:?}"),
    }
    assert!(!file.exists());
    served.await.unwrap();
}

/// Sign-out reads the file under the lock: a refresh that holds the lock stores its rotated
/// token first, and that token is the one revoked.
#[tokio::test]
async fn sign_out_waits_for_a_refresh_and_revokes_its_token() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeIssuer::bind().await;
    let issuer = fake.issuer.clone();
    let file = write_signed_in(dir.path(), &issuer, "at", REFRESH_OLD, 0);
    let discovery = json!({
        "revocation_endpoint": format!("{}/oauth/revoke", issuer.as_str()),
    })
    .to_string();
    let served = fake.serve(vec![(200, discovery), (200, String::new())]);
    // A refresh in another process, holding the lock.
    let held = lock(&dir.path().join(LOCK_FILE)).unwrap();
    let out = {
        let (issuer, file) = (issuer.clone(), file.clone());
        tokio::spawn(async move { sign_out(&issuer, &file).await })
    };
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!out.is_finished() && !served.is_finished());
    // It stores the rotated token, then lets go.
    write_signed_in(dir.path(), &issuer, "at-new", REFRESH_NEW, 0);
    drop(held);
    assert_eq!(out.await.unwrap().unwrap(), SignOut::Revoked);
    assert!(!file.exists());
    let seen = served.await.unwrap();
    assert_eq!(seen[1].form["token"], REFRESH_NEW);
}

#[test]
fn the_email_comes_from_the_id_token_when_it_is_plain() {
    let email = |claims: Value| id_token_email(&jwt_with(&claims, "id"));
    assert_eq!(
        email(json!({"email": "a@example.com"})).as_deref(),
        Some("a@example.com")
    );
    assert_eq!(
        email(json!({"https://api.openai.com/profile": {"email": "b@example.com"}})).as_deref(),
        Some("b@example.com")
    );
    assert_eq!(email(json!({"sub": "x"})), None);
    assert_eq!(email(json!({"email": "a@example.com\u{1b}[2J"})), None);
    assert_eq!(email(json!({"email": "a@example.com\nok"})), None);
    assert_eq!(email(json!({"email": "not-an-email"})), None);
}

#[test]
fn issuers_are_https_or_loopback() {
    assert!(Issuer::new("http://example.com").is_err());
    assert!(Issuer::new("http://localhost:1").is_err());
    assert!(Issuer::new("https://auth.example/").is_ok());
    let i = Issuer::new("https://auth.example/").unwrap();
    assert!(i.same_origin("https://auth.example/oauth/revoke"));
    assert!(!i.same_origin("https://auth.example.evil/revoke"));
    assert_eq!(Issuer::default().as_str(), ISSUER);
}
