//! Sign in with ChatGPT (#142): crab's own sign-in to a ChatGPT plan, and the
//! [`TokenSource`] over it.
//!
//! What it does, as checked live in `spikes/siwc` (`spikes/siwc/RESULTS.md`):
//!
//! - **Sign-in = registration.** The browser opens the issuer's authorize endpoint with
//!   `client_id=dynamic_agent_client`, `agent_name_hint=crab`, a stable per-install
//!   `ext_agent_host_id`, the plan scopes, `resource`, PKCE (S256), `state` and `nonce`. The
//!   redirect goes to a listener on `127.0.0.1` (an ephemeral port, path `/auth/callback`).
//!   The callback carries the `code` and the `client_id` the issuer gave this install (an
//!   `oaiapp_…` id); there is no separate registration call.
//! - **The listener** binds `127.0.0.1` only, answers a wrong path with 404 and a wrong
//!   `state` with 400 and keeps waiting, takes exactly one callback with the right `state`,
//!   then closes (a second callback finds nothing listening). It gives up after five minutes.
//!   Each connection is read in its own task, so an idle one does not hold up the callback.
//! - **Code exchange and refresh** are form-encoded `POST`s to the token endpoint with the
//!   issued `client_id` and `resource`. The ID token's `iss`, `aud` and `nonce` are checked;
//!   its signature is not (it comes straight from the token endpoint over TLS, and nothing
//!   here trusts it for more than that check).
//! - **Storage**: `chatgpt.json` in the agent's state directory, mode 0600, replaced
//!   atomically under a lock (`chatgpt.lock`) that also serializes refreshes between crab
//!   processes. The per-install host id is `chatgpt-host-id` beside it and outlives a
//!   sign-out, so a new sign-in is the same install to the issuer.
//! - **Refresh** when the access token is at most five minutes from expiry, and once after a
//!   401. The refresh token rotates; the new one is stored before it is used.
//! - **Sign-out** revokes the refresh token at the `revocation_endpoint` of the issuer's
//!   discovery document, then deletes the file even when revocation fails, all under the
//!   lock (a refresh cannot store a token that is never revoked).
//!
//! No token reaches `Debug`, an error, a log line, an event or a journal: errors name the
//! file, the HTTP status and the OAuth error code only.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use super::LlmError;
use super::provider::{Secret, TokenSource};
use super::token_file::{
    check_private, check_replaceable, create_private_dir, jwt_claims, jwt_exp, lock,
    oauth_error_code, write_private,
};

/// The production issuer.
pub const ISSUER: &str = "https://auth.openai.com";
/// The client id of the registration request: the issuer gives the install its own id.
pub const REGISTRATION_CLIENT_ID: &str = "dynamic_agent_client";
/// The plan scopes: `offline_access` for a refresh token, `chatgpt.tokens.use.direct` to
/// use the plan from the agent.
pub const SCOPE: &str =
    "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct";
/// The scope without which the tokens cannot use the plan.
pub const PLAN_SCOPE: &str = "chatgpt.tokens.use.direct";
/// The API the tokens are for: `resource` of every token request, and the provider's base.
pub const RESOURCE: &str = "https://api.openai.com/v1";
/// The sign-in file, in the agent's state directory.
pub const FILE_NAME: &str = "chatgpt.json";
/// The per-install host id, beside it.
pub const HOST_ID_FILE: &str = "chatgpt-host-id";
const LOCK_FILE: &str = "chatgpt.lock";
pub const CALLBACK_PATH: &str = "/auth/callback";
/// How long a sign-in waits for the browser.
pub const SIGN_IN_TIMEOUT: Duration = Duration::from_secs(5 * 60);
const EXPIRY_WINDOW_SECS: i64 = 5 * 60;
const HTTP_TIMEOUT: Duration = Duration::from_secs(45);
/// One connection to the listener: its request head must arrive within this, and fit in
/// [`MAX_REQUEST`].
const CONNECTION_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_REQUEST: usize = 16 * 1024;
/// Connections to the listener read at once; one more waits for a free slot (an idle one
/// frees its slot after [`CONNECTION_TIMEOUT`]).
const MAX_CONNECTIONS: usize = 16;
/// The pause after a failed `accept`, so that a lasting failure is not a busy loop.
const ACCEPT_BACKOFF: Duration = Duration::from_millis(100);
const FILE_VERSION: u32 = 1;

/// The sign-in file in the agent's state directory (`<state root>/agent`).
#[must_use]
pub fn file_in(agent_dir: &Path) -> PathBuf {
    agent_dir.join(FILE_NAME)
}

/// The OAuth issuer: [`ISSUER`], or a loopback one in tests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Issuer {
    base: String,
}

impl Default for Issuer {
    fn default() -> Self {
        Self::openai()
    }
}

impl Issuer {
    #[must_use]
    pub fn openai() -> Self {
        Self {
            base: ISSUER.to_owned(),
        }
    }

    /// Another issuer: `https://`, or `http://127.0.0.1:<port>` (a fake one in tests). Tokens
    /// go to it, so nothing else.
    pub fn new(base: &str) -> Result<Self, LlmError> {
        let base = base.trim_end_matches('/');
        let ok = base.starts_with("https://") || base.starts_with("http://127.0.0.1:");
        if !ok {
            return Err(LlmError::Config(format!(
                "the sign-in issuer must be an https:// URL, not {base}"
            )));
        }
        Ok(Self {
            base: base.to_owned(),
        })
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.base
    }

    fn authorize_url(&self) -> String {
        format!("{}/api/accounts/authorize", self.base)
    }

    fn token_url(&self) -> String {
        format!("{}/api/accounts/oauth/token", self.base)
    }

    fn discovery_url(&self) -> String {
        format!("{}/.well-known/openid-configuration", self.base)
    }

    /// Whether `url` is on this issuer's origin (scheme, host and port).
    fn same_origin(&self, url: &str) -> bool {
        url.strip_prefix(&self.base)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
    }
}

/// What `chatgpt.json` holds. Not `Debug`: it holds tokens.
#[derive(Serialize, Deserialize, Clone)]
struct Doc {
    version: u32,
    issuer: String,
    client_id: String,
    access_token: String,
    refresh_token: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    id_token: Option<String>,
    /// Unix seconds.
    expires_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    scope: Option<String>,
    signed_in_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    refreshed_at: Option<DateTime<Utc>>,
}

impl Doc {
    fn needs_refresh(&self, now: i64) -> bool {
        self.expires_at - now <= EXPIRY_WINDOW_SECS
    }
}

fn config(msg: impl Into<String>) -> LlmError {
    LlmError::Config(msg.into())
}

fn sign_in_error(msg: String) -> LlmError {
    LlmError::Api {
        status: 401,
        kind: "authentication_error".into(),
        message: msg,
        retry_after: None,
    }
}

fn transport(what: &str, e: reqwest::Error) -> LlmError {
    LlmError::Transport(format!("{what}: {}", e.without_url()))
}

fn not_signed_in(file: &Path) -> LlmError {
    sign_in_error(format!(
        "not signed in with ChatGPT ({} does not exist): run `crab login chatgpt`",
        file.display()
    ))
}

/// Read and check the sign-in file. `Ok(None)`: there is none.
fn read_doc(file: &Path) -> Result<Option<Doc>, LlmError> {
    let meta = match std::fs::metadata(file) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(config(format!("{}: {e}", file.display()))),
    };
    check_private(file, &meta).map_err(config)?;
    let bytes = std::fs::read(file).map_err(|e| config(format!("{}: {e}", file.display())))?;
    // The parse error is not shown: it may quote a token.
    let doc: Doc = serde_json::from_slice(&bytes).map_err(|_| {
        config(format!(
            "{} is not a valid ChatGPT sign-in: run `crab login chatgpt` again",
            file.display()
        ))
    })?;
    if doc.version != FILE_VERSION {
        return Err(config(format!(
            "{} has sign-in format {} (this crab reads {FILE_VERSION}): run `crab login chatgpt` \
             again",
            file.display(),
            doc.version
        )));
    }
    Ok(Some(doc))
}

fn write_doc(file: &Path, doc: &Doc) -> std::io::Result<()> {
    let bytes = serde_json::to_vec_pretty(doc).map_err(std::io::Error::other)?;
    if let Some(dir) = file.parent() {
        create_private_dir(dir)?;
    }
    write_private(file, &bytes)
}

fn http_client() -> Result<reqwest::Client, LlmError> {
    super::http::client_builder()
        .timeout(HTTP_TIMEOUT)
        .build()
        .map_err(|e| config(format!("HTTP client: {e}")))
}

/// `n` random bytes, base64url without padding.
fn random_b64(n: usize) -> Result<String, LlmError> {
    let mut b = vec![0u8; n];
    getrandom::fill(&mut b).map_err(|e| config(format!("no randomness: {e}")))?;
    Ok(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b))
}

fn pkce_challenge(verifier: &str) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}

/// The install's host id (`urn:uuid:…`), made on first use and kept across sign-outs.
pub fn host_id(agent_dir: &Path) -> Result<String, LlmError> {
    let file = agent_dir.join(HOST_ID_FILE);
    let io = |e: std::io::Error| config(format!("{}: {e}", file.display()));
    match std::fs::read_to_string(&file) {
        Ok(text) => {
            if let Ok(id) = uuid::Uuid::parse_str(text.trim()) {
                return Ok(format!("urn:uuid:{id}"));
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(io(e)),
    }
    let id = uuid::Uuid::new_v4();
    create_private_dir(agent_dir).map_err(io)?;
    write_private(&file, format!("{id}\n").as_bytes()).map_err(io)?;
    Ok(format!("urn:uuid:{id}"))
}

/// The answer of the token endpoint, `2xx` or not.
async fn token_request(
    http: &reqwest::Client,
    url: &str,
    form: &[(&str, &str)],
    what: &str,
) -> Result<Value, (u16, Option<String>, LlmError)> {
    let resp = http
        .post(url)
        .header("accept", "application/json")
        .form(form)
        .send()
        .await
        .map_err(|e| (0, None, transport(what, e)))?;
    let status = resp.status().as_u16();
    let body = resp
        .text()
        .await
        .map_err(|e| (status, None, transport(what, e)))?;
    if !(200..300).contains(&status) {
        let code = oauth_error_code(&body);
        let shown = code.as_deref().unwrap_or("no error code");
        let e = if matches!(status, 408 | 429) || status >= 500 {
            LlmError::Api {
                status,
                kind: "token_refresh_error".into(),
                message: format!("{what}: the token endpoint answered HTTP {status} ({shown})"),
                retry_after: None,
            }
        } else {
            sign_in_error(format!("{what} was refused (HTTP {status}, {shown})"))
        };
        return Err((status, code, e));
    }
    serde_json::from_str(&body).map_err(|_| {
        (
            status,
            None,
            LlmError::Transport(format!("{what}: the answer is not JSON")),
        )
    })
}

fn text(v: &Value) -> Option<String> {
    v.as_str().filter(|s| !s.is_empty()).map(str::to_owned)
}

fn expires_at(answer: &Value, access: &str, now: i64) -> i64 {
    answer["expires_in"]
        .as_i64()
        .filter(|s| *s > 0)
        .map(|s| now + s)
        .or_else(|| jwt_exp(access))
        .unwrap_or(now + 3600)
}

// ---- sign-in ---------------------------------------------------------------------------

/// A sign-in waiting for its callback: the listener is bound, the URL is ready to open.
pub struct PendingSignIn {
    listener: TcpListener,
    url: String,
    redirect_uri: String,
    state: String,
    nonce: String,
    verifier: String,
    issuer: Issuer,
}

impl std::fmt::Debug for PendingSignIn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PendingSignIn")
            .field("redirect_uri", &self.redirect_uri)
            .finish_non_exhaustive()
    }
}

/// A finished sign-in.
#[derive(Clone)]
pub struct SignedIn {
    pub file: PathBuf,
    /// The scopes granted.
    pub scope: Option<String>,
    /// The account's email, from the ID token: shown once after the sign-in, so that a
    /// sign-in to the wrong account is seen. Not logged anywhere.
    pub email: Option<String>,
}

impl std::fmt::Debug for SignedIn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SignedIn")
            .field("file", &self.file)
            .field("scope", &self.scope)
            .finish_non_exhaustive()
    }
}

/// Bind the listener and build the authorize URL. `agent_dir` holds the host id.
pub async fn start(issuer: &Issuer, agent_dir: &Path) -> Result<PendingSignIn, LlmError> {
    let host = host_id(agent_dir)?;
    let listener = TcpListener::bind(("127.0.0.1", 0))
        .await
        .map_err(|e| config(format!("cannot listen on 127.0.0.1 for the sign-in: {e}")))?;
    let port = listener
        .local_addr()
        .map_err(|e| config(format!("the sign-in listener: {e}")))?
        .port();
    let redirect_uri = format!("http://127.0.0.1:{port}{CALLBACK_PATH}");
    let (state, nonce, verifier) = (random_b64(32)?, random_b64(32)?, random_b64(48)?);
    let challenge = pkce_challenge(&verifier);
    let url = reqwest::Url::parse_with_params(
        &issuer.authorize_url(),
        [
            ("client_id", REGISTRATION_CLIENT_ID),
            ("response_type", "code"),
            ("redirect_uri", redirect_uri.as_str()),
            ("scope", SCOPE),
            ("resource", RESOURCE),
            ("state", state.as_str()),
            ("nonce", nonce.as_str()),
            ("code_challenge_method", "S256"),
            ("code_challenge", challenge.as_str()),
            ("ext_agent_host_id", host.as_str()),
            ("agent_name_hint", crate::names::NAME),
        ],
    )
    .map_err(|e| config(format!("the authorize URL: {e}")))?
    .to_string();
    Ok(PendingSignIn {
        listener,
        url,
        redirect_uri,
        state,
        nonce,
        verifier,
        issuer: issuer.clone(),
    })
}

/// One request to the listener: the request target, or `None` when it is not a readable
/// `GET` within the limits.
async fn read_target(stream: &mut tokio::net::TcpStream) -> Option<String> {
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 2048];
    let read = async {
        loop {
            let n = stream.read(&mut chunk).await.ok()?;
            if n == 0 {
                return None;
            }
            buf.extend_from_slice(&chunk[..n]);
            if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                return Some(());
            }
            if buf.len() > MAX_REQUEST {
                return None;
            }
        }
    };
    tokio::time::timeout(CONNECTION_TIMEOUT, read)
        .await
        .ok()??;
    let head = String::from_utf8_lossy(&buf);
    let line = head.lines().next()?;
    let mut parts = line.split(' ');
    if parts.next()? != "GET" {
        return None;
    }
    parts.next().map(str::to_owned)
}

async fn reply(stream: &mut tokio::net::TcpStream, status: u16, title: &str, text: &str) {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        404 => "Not Found",
        405 => "Method Not Allowed",
        _ => "Error",
    };
    let body = format!(
        "<!DOCTYPE html><html><head><meta charset=\"utf-8\"><title>{title}</title>\
         <style>body{{font-family:system-ui,sans-serif;max-width:32rem;margin:4rem auto;\
         padding:0 1rem;line-height:1.5}}</style></head><body><h1>{title}</h1><p>{text}</p>\
         </body></html>"
    );
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\ncontent-type: text/html; charset=utf-8\r\n\
         content-length: {}\r\ncache-control: no-store\r\nconnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(head.as_bytes()).await;
    let _ = stream.write_all(body.as_bytes()).await;
    let _ = stream.shutdown().await;
}

/// Escape for the failure page.
fn html(s: &str) -> String {
    s.chars()
        .filter(|c| !c.is_control())
        .take(200)
        .map(|c| match c {
            '<' => "&lt;".to_owned(),
            '>' => "&gt;".to_owned(),
            '&' => "&amp;".to_owned(),
            '"' => "&quot;".to_owned(),
            c => c.to_string(),
        })
        .collect()
}

fn safe_code(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-' || *c == '.')
        .take(64)
        .collect()
}

impl PendingSignIn {
    /// The URL to open in the browser.
    #[must_use]
    pub fn url(&self) -> &str {
        &self.url
    }

    #[must_use]
    pub fn redirect_uri(&self) -> &str {
        &self.redirect_uri
    }

    /// Wait for the callback (at most `timeout`), exchange the code, store the tokens in
    /// `file`. The listener is closed when this returns.
    ///
    /// Each connection is read in its own task (a bounded number at once), so a
    /// connection that sends nothing (a browser's preconnect, an idle local client) does not
    /// hold up the callback. The first callback with the right `state` is the only one taken.
    pub async fn finish(self, file: &Path, timeout: Duration) -> Result<SignedIn, LlmError> {
        let Self {
            listener,
            redirect_uri,
            state,
            nonce,
            verifier,
            issuer,
            ..
        } = self;
        let deadline = tokio::time::Instant::now() + timeout;
        let (tx, mut rx) = tokio::sync::oneshot::channel();
        let tx: CallbackSlot = Arc::new(std::sync::Mutex::new(Some(tx)));
        let state: Arc<str> = state.into();
        let slots = Arc::new(tokio::sync::Semaphore::new(MAX_CONNECTIONS));
        let mut connections = tokio::task::JoinSet::new();
        let callback = loop {
            tokio::select! {
                cb = &mut rx => break cb.ok(),
                () = tokio::time::sleep_until(deadline) => break None,
                accepted = accept(&listener, &slots) => match accepted {
                    Ok((stream, slot)) => {
                        connections.spawn(serve_connection(
                            stream,
                            slot,
                            state.clone(),
                            tx.clone(),
                        ));
                    }
                    // Out of descriptors, or a connection reset before it was accepted: not
                    // retried in a busy loop.
                    Err(_) => tokio::time::sleep(ACCEPT_BACKOFF).await,
                },
            }
            while connections.try_join_next().is_some() {}
        };
        // The listener closes now, whatever the callback says, and every other connection
        // with it.
        drop(listener);
        connections.abort_all();
        let Some((mut stream, q)) = callback else {
            return Err(sign_in_error(format!(
                "the sign-in timed out: no answer from the browser within {} minutes",
                timeout.as_secs().div_ceil(60)
            )));
        };
        let res = complete(&q, &issuer, &redirect_uri, &verifier, &nonce, file).await;
        match &res {
            Ok(_) => {
                reply(
                    &mut stream,
                    200,
                    "Signed in to crab",
                    "crab can now use your ChatGPT plan. You can close this tab and go back to \
                     the terminal.",
                )
                .await;
            }
            Err(e) => {
                let msg = html(&e.to_string());
                reply(&mut stream, 400, "Sign-in failed", &msg).await;
            }
        }
        res
    }
}

/// Where the one callback of a sign-in goes: taken by the first connection that has it.
type CallbackSlot = Arc<
    std::sync::Mutex<
        Option<
            tokio::sync::oneshot::Sender<(
                tokio::net::TcpStream,
                std::collections::HashMap<String, String>,
            )>,
        >,
    >,
>;

/// The next connection, once one of the [`MAX_CONNECTIONS`] slots is free.
async fn accept(
    listener: &TcpListener,
    slots: &Arc<tokio::sync::Semaphore>,
) -> std::io::Result<(tokio::net::TcpStream, tokio::sync::OwnedSemaphorePermit)> {
    let slot = slots
        .clone()
        .acquire_owned()
        .await
        .map_err(std::io::Error::other)?;
    let (stream, _) = listener.accept().await?;
    Ok((stream, slot))
}

/// One connection to the listener: answered here, unless it is the callback with the right
/// `state`, which goes to [`PendingSignIn::finish`] through `callback`.
async fn serve_connection(
    mut stream: tokio::net::TcpStream,
    _slot: tokio::sync::OwnedSemaphorePermit,
    state: Arc<str>,
    callback: CallbackSlot,
) {
    let Some(target) = read_target(&mut stream).await else {
        reply(&mut stream, 405, "Not a sign-in", "Nothing here.").await;
        return;
    };
    let Ok(url) = reqwest::Url::parse(&format!("http://127.0.0.1{target}")) else {
        reply(&mut stream, 400, "Not a sign-in", "Nothing here.").await;
        return;
    };
    if url.path() != CALLBACK_PATH {
        reply(&mut stream, 404, "Not found", "Nothing here.").await;
        return;
    }
    let q: std::collections::HashMap<String, String> = url.query_pairs().into_owned().collect();
    let state_ok = q
        .get("state")
        .is_some_and(|s| bool::from(s.as_bytes().ct_eq(state.as_bytes())));
    if !state_ok {
        // Not this sign-in's callback (a stale tab, another page): keep waiting.
        reply(
            &mut stream,
            400,
            "Sign-in not recognized",
            "This answer does not belong to the sign-in that crab is waiting for.",
        )
        .await;
        return;
    }
    let taken = callback.lock().ok().and_then(|mut slot| slot.take());
    match taken {
        Some(tx) => {
            // A send that fails: the sign-in ended meanwhile (timed out); the stream closes.
            let _ = tx.send((stream, q));
        }
        None => {
            reply(
                &mut stream,
                400,
                "Sign-in already answered",
                "crab has already received the answer to this sign-in.",
            )
            .await;
        }
    }
}

/// After the callback: check it, exchange the code, check the answer, store it.
async fn complete(
    q: &std::collections::HashMap<String, String>,
    issuer: &Issuer,
    redirect_uri: &str,
    verifier: &str,
    nonce: &str,
    file: &Path,
) -> Result<SignedIn, LlmError> {
    if let Some(err) = q.get("error") {
        let code = safe_code(err);
        let hint = if code == "access_denied" {
            " (the sign-in was declined, or the plan does not allow its use by other apps)"
        } else {
            ""
        };
        return Err(sign_in_error(format!(
            "the sign-in was not completed: {code}{hint}"
        )));
    }
    // RFC 9207: an `iss` in the answer must be the issuer the sign-in went to.
    if let Some(iss) = q.get("iss")
        && iss.trim_end_matches('/') != issuer.as_str()
    {
        return Err(sign_in_error(
            "the sign-in answer came from another issuer than the one asked".into(),
        ));
    }
    let (Some(code), Some(client_id)) = (q.get("code"), q.get("client_id")) else {
        return Err(sign_in_error(
            "the sign-in answer has no code or no client id".into(),
        ));
    };
    if client_id.is_empty() || client_id.len() > 200 {
        return Err(sign_in_error(
            "the sign-in answer has no valid client id".into(),
        ));
    }
    let http = http_client()?;
    let answer = token_request(
        &http,
        &issuer.token_url(),
        &[
            ("grant_type", "authorization_code"),
            ("client_id", client_id),
            ("code", code),
            ("code_verifier", verifier),
            ("redirect_uri", redirect_uri),
            ("resource", RESOURCE),
        ],
        "the sign-in code exchange",
    )
    .await
    .map_err(|(_, _, e)| e)?;
    let (Some(access), Some(refresh)) = (
        text(&answer["access_token"]),
        text(&answer["refresh_token"]),
    ) else {
        return Err(sign_in_error(
            "the sign-in answer has no access token or no refresh token".into(),
        ));
    };
    let scope = text(&answer["scope"]);
    if let Some(s) = &scope
        && !s.split_whitespace().any(|x| x == PLAN_SCOPE)
    {
        return Err(sign_in_error(format!(
            "the sign-in did not grant the use of the ChatGPT plan (scope {PLAN_SCOPE} is \
             missing)"
        )));
    }
    let id_token = text(&answer["id_token"]);
    let Some(id) = id_token.as_deref() else {
        return Err(sign_in_error("the sign-in answer has no ID token".into()));
    };
    check_id_token(id, issuer, client_id, nonce, Utc::now().timestamp())?;
    let email = id_token_email(id);
    let now = Utc::now();
    let doc = Doc {
        version: FILE_VERSION,
        issuer: issuer.as_str().to_owned(),
        client_id: client_id.clone(),
        expires_at: expires_at(&answer, &access, now.timestamp()),
        access_token: access,
        refresh_token: refresh,
        id_token,
        scope: scope.clone(),
        signed_in_at: now,
        refreshed_at: None,
    };
    let file_owned = file.to_path_buf();
    let dir = file
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .to_path_buf();
    tokio::task::spawn_blocking(move || -> std::io::Result<()> {
        create_private_dir(&dir)?;
        let _lock = lock(&dir.join(LOCK_FILE))?;
        write_doc(&file_owned, &doc)
    })
    .await
    .map_err(|e| config(format!("storing the sign-in: {e}")))?
    .map_err(|e| config(format!("{}: {e}", file.display())))?;
    Ok(SignedIn {
        file: file.to_path_buf(),
        scope,
        email,
    })
}

/// The account's email in the ID token's claims (`email`, or the one of the OpenAI profile
/// claim), when it is a plain one-line value.
fn id_token_email(id_token: &str) -> Option<String> {
    let claims = jwt_claims(id_token)?;
    let email = claims
        .get("email")
        .and_then(Value::as_str)
        .or_else(|| {
            claims
                .get("https://api.openai.com/profile")
                .and_then(|p| p.get("email"))
                .and_then(Value::as_str)
        })?
        .trim();
    let plain = !email.is_empty()
        && email.len() <= 254
        && email.contains('@')
        && !email.chars().any(|c| c.is_control() || c.is_whitespace());
    plain.then(|| email.to_owned())
}

/// The ID token's claims against the sign-in: issuer, audience (the issued client id),
/// nonce, expiry. The signature is not checked: the token came straight from the token
/// endpoint over TLS (OIDC Core 3.1.3.7, item 6), and it is used for nothing else.
fn check_id_token(
    id_token: &str,
    issuer: &Issuer,
    client_id: &str,
    nonce: &str,
    now: i64,
) -> Result<(), LlmError> {
    let bad = |what: &str| sign_in_error(format!("the sign-in's ID token {what}"));
    let claims = jwt_claims(id_token).ok_or_else(|| bad("cannot be read"))?;
    let iss = claims
        .get("iss")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if iss.trim_end_matches('/') != issuer.as_str() {
        return Err(bad("names another issuer"));
    }
    let aud_ok = match claims.get("aud") {
        Some(Value::String(a)) => a == client_id,
        Some(Value::Array(a)) => a.iter().any(|x| x.as_str() == Some(client_id)),
        _ => false,
    };
    if !aud_ok {
        return Err(bad("is for another client"));
    }
    let n = claims
        .get("nonce")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if !bool::from(n.as_bytes().ct_eq(nonce.as_bytes())) {
        return Err(bad("does not answer this sign-in (nonce)"));
    }
    if claims
        .get("exp")
        .and_then(Value::as_i64)
        .is_some_and(|exp| exp + 60 < now)
    {
        return Err(bad("has expired"));
    }
    Ok(())
}

/// Open `url` in the browser, if there is a way to; errors are ignored (the URL is
/// printed anyway).
pub fn open_browser(url: &str) {
    let program = if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    let _ = std::process::Command::new(program)
        .arg(url)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
}

/// A whole interactive sign-in: bind, print the URL (`say`), open the browser when
/// `browser`, wait, store.
pub async fn sign_in(
    issuer: &Issuer,
    agent_dir: &Path,
    browser: bool,
    say: &mut (dyn FnMut(&str) + Send),
) -> Result<SignedIn, LlmError> {
    let pending = start(issuer, agent_dir).await?;
    say(&format!(
        "Sign in with ChatGPT: open this URL in a browser on this machine (waiting {} minutes \
         for {}):\n\n  {}\n",
        SIGN_IN_TIMEOUT.as_secs() / 60,
        pending.redirect_uri(),
        pending.url()
    ));
    if browser {
        say("opening it in your browser…");
        open_browser(pending.url());
    }
    pending.finish(&file_in(agent_dir), SIGN_IN_TIMEOUT).await
}

// ---- sign-out --------------------------------------------------------------------------

/// What a sign-out did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SignOut {
    /// There was no sign-in.
    NotSignedIn,
    /// Revoked at the issuer, file deleted.
    Revoked,
    /// The file was deleted; revocation failed (why, without a token).
    NotRevoked(String),
}

/// Revoke the refresh token and delete the sign-in file (also when revocation fails).
///
/// All of it under the sign-in lock: a refresh in another process either stored its rotated
/// token before (that one is revoked) or finds no sign-in after.
pub async fn sign_out(issuer: &Issuer, file: &Path) -> Result<SignOut, LlmError> {
    let dir = file
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .to_path_buf();
    if !dir.is_dir() {
        return Ok(SignOut::NotSignedIn);
    }
    let lock_file = dir.join(LOCK_FILE);
    let guard = tokio::task::spawn_blocking(move || lock(&lock_file))
        .await
        .map_err(|e| config(format!("locking the sign-in: {e}")))?
        .map_err(|e| config(format!("{}: cannot lock the sign-in: {e}", file.display())))?;
    let doc = match read_doc(file) {
        Ok(Some(d)) => Some(d),
        Ok(None) => return Ok(SignOut::NotSignedIn),
        // Unreadable (bad mode, bad JSON): still deleted below, nothing to revoke with.
        Err(_) => None,
    };
    let outcome = match &doc {
        Some(d) => match revoke(issuer, d).await {
            Ok(()) => SignOut::Revoked,
            Err(why) => SignOut::NotRevoked(why),
        },
        None => SignOut::NotRevoked("the sign-in file could not be read".into()),
    };
    let file_owned = file.to_path_buf();
    tokio::task::spawn_blocking(move || -> std::io::Result<()> {
        let res = match std::fs::remove_file(&file_owned) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        };
        drop(guard);
        res
    })
    .await
    .map_err(|e| config(format!("deleting the sign-in: {e}")))?
    .map_err(|e| config(format!("{}: {e}", file.display())))?;
    Ok(outcome)
}

async fn revoke(issuer: &Issuer, doc: &Doc) -> Result<(), String> {
    if doc.issuer.trim_end_matches('/') != issuer.as_str() {
        return Err("the sign-in is from another issuer".into());
    }
    let http = http_client().map_err(|e| e.to_string())?;
    let disc = http
        .get(issuer.discovery_url())
        .send()
        .await
        .map_err(|e| format!("discovery: {}", e.without_url()))?;
    if !disc.status().is_success() {
        return Err(format!("discovery: HTTP {}", disc.status().as_u16()));
    }
    let v: Value = serde_json::from_str(&disc.text().await.unwrap_or_default())
        .map_err(|_| "discovery: the answer is not JSON".to_owned())?;
    let Some(endpoint) = v["revocation_endpoint"].as_str() else {
        return Err("the issuer names no revocation endpoint".into());
    };
    // The refresh token goes there: only to the issuer's own origin.
    if !issuer.same_origin(endpoint) {
        return Err("the revocation endpoint is not on the issuer's origin".into());
    }
    let resp = http
        .post(endpoint)
        .form(&[
            ("token", doc.refresh_token.as_str()),
            ("token_type_hint", "refresh_token"),
            ("client_id", doc.client_id.as_str()),
        ])
        .send()
        .await
        .map_err(|e| format!("revocation: {}", e.without_url()))?;
    let status = resp.status().as_u16();
    if (200..300).contains(&status) {
        Ok(())
    } else {
        let body = resp.text().await.unwrap_or_default();
        let code = oauth_error_code(&body).unwrap_or_else(|| "no error code".into());
        Err(format!("revocation: HTTP {status} ({code})"))
    }
}

/// Whether there is a sign-in in `file` (readable or not).
#[must_use]
pub fn signed_in(file: &Path) -> bool {
    file.exists()
}

// ---- token source ----------------------------------------------------------------------

#[derive(Default)]
struct State {
    /// A refresh whose result could not be stored: used while the file still holds what it
    /// replaced.
    unsaved: Option<Unsaved>,
}

struct Unsaved {
    replaced: String,
    doc: Doc,
}

/// The [`TokenSource`] of provider `chatgpt`: the access token of the sign-in in `file`,
/// refreshed when needed.
pub struct SiwcAuth {
    file: PathBuf,
    issuer: Issuer,
    http: reqwest::Client,
    state: tokio::sync::Mutex<State>,
}

impl std::fmt::Debug for SiwcAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SiwcAuth")
            .field("file", &self.file)
            .field("issuer", &self.issuer)
            .finish_non_exhaustive()
    }
}

impl SiwcAuth {
    pub fn new(file: impl Into<PathBuf>, issuer: Issuer) -> Result<Self, LlmError> {
        Ok(Self {
            file: file.into(),
            issuer,
            http: http_client()?,
            state: tokio::sync::Mutex::new(State::default()),
        })
    }

    #[must_use]
    pub fn file(&self) -> &Path {
        &self.file
    }

    fn current(&self, st: &mut State) -> Result<Doc, LlmError> {
        let Some(on_disk) = read_doc(&self.file)? else {
            return Err(not_signed_in(&self.file));
        };
        if on_disk.issuer.trim_end_matches('/') != self.issuer.as_str() {
            return Err(sign_in_error(format!(
                "the sign-in in {} is from another issuer: run `crab login chatgpt` again",
                self.file.display()
            )));
        }
        match &st.unsaved {
            Some(u) if u.replaced == on_disk.refresh_token => Ok(u.doc.clone()),
            _ => {
                st.unsaved = None;
                Ok(on_disk)
            }
        }
    }

    /// Refresh `from`, under the cross-process lock. When another process refreshed
    /// meanwhile, its tokens are used instead.
    async fn refresh(&self, st: &mut State, from: Doc, rejected: bool) -> Result<Doc, LlmError> {
        let name = self.file.display().to_string();
        let dir = self
            .file
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf();
        let lock_file = dir.join(LOCK_FILE);
        let guard = tokio::task::spawn_blocking(move || lock(&lock_file))
            .await
            .map_err(|e| config(format!("locking the sign-in: {e}")))?
            .map_err(|e| config(format!("{name}: cannot lock the sign-in: {e}")))?;

        // Under the lock: the file may hold newer tokens than `from`. Then `from`'s refresh
        // token has been rotated away: when theirs cannot be used as they are, the refresh
        // starts from theirs (using `from`'s again would be refused as reused). The one
        // exception is a file that still holds what an unsaved refresh replaced: `from` is
        // the newer one there.
        let from = match read_doc(&self.file)? {
            Some(theirs)
                if theirs.refresh_token != from.refresh_token
                    && !st
                        .unsaved
                        .as_ref()
                        .is_some_and(|u| u.replaced == theirs.refresh_token) =>
            {
                let usable = !theirs.needs_refresh(Utc::now().timestamp())
                    && !(rejected && theirs.access_token == from.access_token);
                if usable {
                    st.unsaved = None;
                    return Ok(theirs);
                }
                theirs
            }
            _ => from,
        };
        if from.issuer.trim_end_matches('/') != self.issuer.as_str() {
            return Err(sign_in_error(format!(
                "the sign-in in {name} is from another issuer: run `crab login chatgpt` again"
            )));
        }
        check_replaceable(&self.file).map_err(|e| {
            config(format!(
                "the ChatGPT sign-in in {name} has to be refreshed, but the file cannot be \
                 replaced ({e})"
            ))
        })?;

        let answer = token_request(
            &self.http,
            &self.issuer.token_url(),
            &[
                ("grant_type", "refresh_token"),
                ("client_id", from.client_id.as_str()),
                ("refresh_token", from.refresh_token.as_str()),
                ("resource", RESOURCE),
            ],
            "the ChatGPT sign-in refresh",
        )
        .await;
        let answer = match answer {
            Ok(v) => v,
            Err((status, _, e)) if matches!(status, 0 | 408 | 429) || status >= 500 => {
                return Err(e);
            }
            Err((status, code, _)) => {
                let shown = code.as_deref().unwrap_or("no error code");
                return Err(sign_in_error(format!(
                    "the ChatGPT sign-in in {name} could not be refreshed (HTTP {status}, \
                     {shown}): sign in again with `crab login chatgpt`"
                )));
            }
        };
        let Some(access) = text(&answer["access_token"]) else {
            return Err(LlmError::Transport(
                "the ChatGPT sign-in refresh: the answer has no access token".into(),
            ));
        };
        let now = Utc::now();
        let new = Doc {
            expires_at: expires_at(&answer, &access, now.timestamp()),
            access_token: access,
            refresh_token: text(&answer["refresh_token"])
                .unwrap_or_else(|| from.refresh_token.clone()),
            id_token: text(&answer["id_token"]).or_else(|| from.id_token.clone()),
            scope: text(&answer["scope"]).or_else(|| from.scope.clone()),
            refreshed_at: Some(now),
            ..from.clone()
        };
        let (file, fresh) = (self.file.clone(), new.clone());
        let stored = tokio::task::spawn_blocking(move || {
            let res = write_doc(&file, &fresh);
            drop(guard);
            res
        })
        .await
        .map_err(|e| config(format!("storing the refreshed sign-in: {e}")))
        .and_then(|r| r.map_err(|e| config(format!("{name}: {e}"))));
        match stored {
            Ok(()) => st.unsaved = None,
            Err(e) => {
                // The message names the file and the I/O error, never a token.
                tracing::warn!(
                    "the refreshed ChatGPT sign-in could not be stored ({e}); the next crab \
                     process will have to sign in again"
                );
                st.unsaved = Some(Unsaved {
                    replaced: from.refresh_token,
                    doc: new.clone(),
                });
            }
        }
        Ok(new)
    }
}

#[async_trait]
impl TokenSource for SiwcAuth {
    async fn token(&self) -> Result<Secret, LlmError> {
        let mut st = self.state.lock().await;
        let mut d = self.current(&mut st)?;
        if d.needs_refresh(Utc::now().timestamp()) {
            d = self.refresh(&mut st, d, false).await?;
        }
        Ok(Secret::new(d.access_token))
    }

    fn origin(&self) -> String {
        format!("the ChatGPT sign-in in {}", self.file.display())
    }

    fn headers(&self) -> Vec<(String, String)> {
        vec![("originator".to_owned(), crate::names::NAME.to_owned())]
    }

    async fn renew_rejected(&self, rejected: &Secret) -> Result<bool, LlmError> {
        let mut st = self.state.lock().await;
        let mut d = self.current(&mut st)?;
        // Another process may have refreshed since the rejected token was read.
        if d.access_token == rejected.expose() {
            d = self.refresh(&mut st, d, true).await?;
        }
        Ok(d.access_token != rejected.expose())
    }
}

#[cfg(test)]
pub(crate) mod tests;
