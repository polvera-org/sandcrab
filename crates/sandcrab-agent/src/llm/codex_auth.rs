//! A [`TokenSource`] over the ChatGPT sign-in that the Codex CLI's `codex login` stored.
//!
//! This reuses another client's sign-in. OpenAI's published terms do not allow that (see
//! `docs/design/agent-providers.md`, "Terms"); the provider that uses this source is
//! therefore only built behind an explicit opt-in flag.
//!
//! What is implemented, from the Codex source (Apache-2.0, studied, not copied):
//!
//! - The tokens are read from `auth.json` in `$CODEX_HOME` (default `~/.codex`): the
//!   `tokens` object with `access_token`, `refresh_token`, `id_token`, `account_id`, and
//!   `last_refresh` beside it. A sign-in kept in the OS credential store is not read.
//! - The access token is refreshed when its JWT `exp` is at most five minutes away (without
//!   a readable `exp`: when `last_refresh` is older than eight days), and once after a 401.
//! - A refresh is a JSON `POST` to the issuer's `/oauth/token` with `grant_type`,
//!   `client_id`, `refresh_token`; the answer's `access_token`, `refresh_token` and
//!   `id_token` replace the stored ones.
//! - Refreshed tokens are written back the way Codex does, so both clients keep working:
//!   under an exclusive lock on `auth.lock`, only if the file still holds the tokens the
//!   refresh started from, as a new `0600` file renamed over the old one. Every other field
//!   of the document is kept as it was.
//!
//! No token reaches `Debug`, an error, a log line or an event.

use std::path::{Path, PathBuf};
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine;
use chrono::{DateTime, Utc};
use serde_json::{Value, json};

use super::LlmError;
use super::provider::{Secret, TokenSource};

/// Where Codex refreshes a ChatGPT sign-in unless the stored tokens name another issuer.
pub const DEFAULT_TOKEN_URL: &str = "https://auth.openai.com/oauth/token";
/// The public OAuth client id of the Codex CLI: a refresh token is bound to the client it
/// was issued to, so a refresh has to name it.
pub const CODEX_CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
/// The ChatGPT-backed endpoint wants the account the token belongs to in this header.
pub const ACCOUNT_HEADER: &str = "chatgpt-account-id";
pub const CODEX_HOME_ENV: &str = "CODEX_HOME";

const EXPIRY_WINDOW_SECS: i64 = 5 * 60;
const STALE_AFTER_DAYS: i64 = 8;
const REFRESH_TIMEOUT: Duration = Duration::from_secs(45);

/// `auth.json` of the Codex home: `$CODEX_HOME`, else `$HOME/.codex`. `lookup` reads a
/// variable; empty values count as unset.
#[must_use]
pub fn auth_file(lookup: &dyn Fn(&str) -> Option<String>) -> Option<PathBuf> {
    let get = |k: &str| lookup(k).filter(|v| !v.trim().is_empty());
    let home = match get(CODEX_HOME_ENV) {
        Some(h) => PathBuf::from(h),
        None => PathBuf::from(get("HOME")?).join(".codex"),
    };
    Some(home.join("auth.json"))
}

/// The tokens of one sign-in, as stored.
#[derive(Clone)]
struct Tokens {
    access: Secret,
    refresh: Secret,
    account_id: Option<String>,
    last_refresh: Option<DateTime<Utc>>,
    /// The issuer and client the refresh token was issued by and to, when recorded.
    issuer: Option<String>,
    client_id: Option<String>,
}

/// Refreshed tokens that could not be written back: used until the file moves on.
struct Unsaved {
    /// The refresh token the file still holds.
    replaced: Secret,
    tokens: Tokens,
}

#[derive(Default)]
struct State {
    unsaved: Option<Unsaved>,
}

/// The stored sign-in of the Codex CLI as a credential source.
pub struct CodexAuth {
    file: PathBuf,
    /// Replaces the token endpoint (tests).
    token_url: Option<String>,
    http: reqwest::Client,
    /// One refresh at a time.
    state: tokio::sync::Mutex<State>,
    /// The account of the token handed out last.
    account: std::sync::Mutex<Option<String>>,
}

impl std::fmt::Debug for CodexAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CodexAuth")
            .field("file", &self.file)
            .field("tokens", &"<redacted>")
            .finish()
    }
}

fn config(msg: String) -> LlmError {
    LlmError::Config(msg)
}

/// The sign-in itself is no longer good: not retried, and not a rejected request.
fn sign_in_error(message: String) -> LlmError {
    LlmError::Api {
        status: 401,
        kind: "authentication_error".into(),
        message,
        retry_after: None,
    }
}

/// The `exp` claim of a JWT, unverified: only used to decide when to refresh.
fn jwt_exp(jwt: &str) -> Option<i64> {
    let payload = jwt.split('.').nth(1)?;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload.trim_end_matches('='))
        .ok()?;
    serde_json::from_slice::<Value>(&bytes).ok()?["exp"].as_i64()
}

impl Tokens {
    fn needs_refresh(&self, now: DateTime<Utc>) -> bool {
        match jwt_exp(self.access.expose()) {
            Some(exp) => exp <= now.timestamp() + EXPIRY_WINDOW_SECS,
            None => self
                .last_refresh
                .is_some_and(|t| t < now - chrono::Duration::days(STALE_AFTER_DAYS)),
        }
    }
}

/// Refuse a credential file that others can read, like any other secret file.
fn check_private(file: &Path, meta: &std::fs::Metadata) -> Result<(), LlmError> {
    if !meta.is_file() {
        return Err(config(format!("{} is not a regular file", file.display())));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = meta.permissions().mode() & 0o777;
        if mode & 0o077 != 0 {
            return Err(config(format!(
                "{} holds sign-in tokens and is accessible to group or others (mode {mode:03o}): \
                 run `chmod 600` on it",
                file.display()
            )));
        }
    }
    Ok(())
}

fn text(v: &Value) -> Option<String> {
    v.as_str()
        .filter(|s| !s.trim().is_empty())
        .map(str::to_owned)
}

/// The tokens of a parsed `auth.json`.
fn tokens_of(file: &Path, doc: &Value) -> Result<Tokens, LlmError> {
    let name = file.display();
    let t = &doc["tokens"];
    let access = text(&t["access_token"]);
    let mode = doc["auth_mode"].as_str().map(str::to_ascii_lowercase);
    let chatgpt = mode.as_deref().is_none_or(|m| m.contains("chatgpt"));
    let Some(access) = access.filter(|_| chatgpt) else {
        let has_key = text(&doc["OPENAI_API_KEY"]).is_some();
        return Err(config(if has_key {
            format!(
                "{name} holds an API key, not a ChatGPT sign-in: use --provider openai with \
                 OPENAI_API_KEY, or sign in with `codex login`"
            )
        } else {
            format!("{name} holds no ChatGPT sign-in: run `codex login`")
        }));
    };
    Ok(Tokens {
        access: Secret::new(access),
        refresh: Secret::new(text(&t["refresh_token"]).unwrap_or_default()),
        account_id: text(&t["account_id"]),
        last_refresh: doc["last_refresh"]
            .as_str()
            .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
            .map(|t| t.with_timezone(&Utc)),
        issuer: text(&t["oauth_provenance"]["issuer"]),
        client_id: text(&t["oauth_provenance"]["client_id"]),
    })
}

fn read_doc(file: &Path) -> Result<Value, LlmError> {
    let name = file.display();
    let meta = std::fs::metadata(file).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            config(format!(
                "no Codex sign-in at {name}: run `codex login` first. A sign-in kept in the OS \
                 credential store is not read: set `cli_auth_credentials_store = \"file\"` in \
                 the Codex configuration and sign in again"
            ))
        } else {
            config(format!("{name}: {e}"))
        }
    })?;
    check_private(file, &meta)?;
    let raw = std::fs::read_to_string(file).map_err(|e| config(format!("{name}: {e}")))?;
    // A parse error may quote the document: only its position is reported.
    serde_json::from_str(&raw).map_err(|e| {
        config(format!(
            "{name} is not valid JSON (line {}, column {})",
            e.line(),
            e.column()
        ))
    })
}

/// Before a refresh: the file must be replaceable, because a refresh that is not stored
/// leaves the Codex CLI with a refresh token that no longer works.
fn check_replaceable(file: &Path) -> std::io::Result<()> {
    let meta = std::fs::metadata(file)?;
    if meta.permissions().readonly() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "the file is read-only",
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.nlink() > 1 {
            return Err(std::io::Error::other("the file is hard-linked"));
        }
    }
    std::fs::OpenOptions::new().write(true).open(file)?;
    Ok(())
}

enum Stored {
    Saved,
    /// The file no longer holds the tokens the refresh started from: these are its tokens.
    Changed(Box<Tokens>),
}

/// Write refreshed tokens back like Codex: lock, compare, replace atomically.
fn store(
    file: &Path,
    from: &Tokens,
    new: &Tokens,
    id_token: Option<&str>,
) -> Result<Stored, LlmError> {
    let io = |e: std::io::Error| config(format!("{}: {e}", file.display()));
    let dir = file.parent().unwrap_or_else(|| Path::new("."));
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join("auth.lock"))
        .map_err(io)?;
    lock.lock().map_err(io)?;

    let mut doc = read_doc(file)?;
    let on_disk = tokens_of(file, &doc)?;
    if on_disk.refresh != from.refresh || on_disk.access != from.access {
        return Ok(Stored::Changed(Box::new(on_disk)));
    }
    doc["tokens"]["access_token"] = new.access.expose().into();
    doc["tokens"]["refresh_token"] = new.refresh.expose().into();
    if let Some(id) = id_token {
        doc["tokens"]["id_token"] = id.into();
    }
    doc["last_refresh"] = json!(new.last_refresh);
    let bytes = serde_json::to_vec_pretty(&doc).map_err(|e| config(e.to_string()))?;

    // A symlink keeps its target; the new file is private from its first byte.
    let target = std::fs::canonicalize(file).map_err(io)?;
    check_replaceable(&target).map_err(io)?;
    let tmp = target
        .parent()
        .unwrap_or(dir)
        .join(format!(".auth-{}.tmp", uuid::Uuid::new_v4().simple()));
    let write = || -> std::io::Result<()> {
        use std::io::Write;
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts.open(&tmp)?;
        f.write_all(&bytes)?;
        f.sync_all()?;
        std::fs::rename(&tmp, &target)
    };
    if let Err(e) = write() {
        let _ = std::fs::remove_file(&tmp);
        return Err(io(e));
    }
    Ok(Stored::Saved)
}

/// The error code of a token endpoint's answer: `{"error": "code"}`,
/// `{"error": {"code": ...}}` or `{"code": ...}`. Never the body itself.
fn refresh_error_code(body: &str) -> Option<String> {
    let v: Value = serde_json::from_str(body).ok()?;
    let code = [&v["error"], &v["error"]["code"], &v["code"]]
        .into_iter()
        .find_map(|c| c.as_str())?;
    let clean: String = code
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .take(64)
        .collect();
    (!clean.is_empty()).then_some(clean)
}

impl CodexAuth {
    pub fn new(file: impl Into<PathBuf>) -> Result<Self, LlmError> {
        let http = super::http::client_builder()
            .timeout(REFRESH_TIMEOUT)
            .build()
            .map_err(|e| LlmError::Config(format!("HTTP client: {e}")))?;
        Ok(Self {
            file: file.into(),
            token_url: None,
            http,
            state: tokio::sync::Mutex::new(State::default()),
            account: std::sync::Mutex::new(None),
        })
    }

    /// Refresh at `url` instead of the issuer's token endpoint (tests).
    #[must_use]
    pub fn with_token_url(mut self, url: impl Into<String>) -> Self {
        self.token_url = Some(url.into());
        self
    }

    #[must_use]
    pub fn file(&self) -> &Path {
        &self.file
    }

    /// The tokens to work with: the file's, unless a refresh could not be written back and
    /// the file still holds what that refresh replaced.
    fn current(&self, st: &mut State) -> Result<Tokens, LlmError> {
        let on_disk = tokens_of(&self.file, &read_doc(&self.file)?)?;
        match &st.unsaved {
            Some(u) if u.replaced == on_disk.refresh => Ok(u.tokens.clone()),
            _ => {
                st.unsaved = None;
                Ok(on_disk)
            }
        }
    }

    fn hand_out(&self, t: &Tokens) -> Secret {
        if let Ok(mut a) = self.account.lock() {
            a.clone_from(&t.account_id);
        }
        t.access.clone()
    }

    fn endpoint(&self, t: &Tokens) -> Result<String, LlmError> {
        if let Some(u) = &self.token_url {
            return Ok(u.clone());
        }
        match &t.issuer {
            // The refresh token goes to this URL: nothing but HTTPS.
            Some(i) if i.starts_with("https://") => {
                Ok(format!("{}/oauth/token", i.trim_end_matches('/')))
            }
            Some(_) => Err(config(format!(
                "{}: the recorded token issuer is not an https:// URL",
                self.file.display()
            ))),
            None => Ok(DEFAULT_TOKEN_URL.to_owned()),
        }
    }

    async fn refresh(
        &self,
        st: &mut State,
        from: Tokens,
        reason: &str,
    ) -> Result<Tokens, LlmError> {
        let name = self.file.display();
        if from.refresh.expose().is_empty() {
            return Err(sign_in_error(format!(
                "the sign-in in {name} has expired and holds no refresh token: run `codex login`"
            )));
        }
        check_replaceable(&self.file).map_err(|e| {
            config(format!(
                "the sign-in in {name} has to be refreshed, but the file cannot be replaced \
                 ({e}); a refresh that is not stored would sign the Codex CLI out"
            ))
        })?;
        let url = self.endpoint(&from)?;
        let body = json!({
            "grant_type": "refresh_token",
            "client_id": from.client_id.as_deref().unwrap_or(CODEX_CLIENT_ID),
            "refresh_token": from.refresh.expose(),
            "refresh_reason": reason,
        });
        let resp = self
            .http
            .post(&url)
            .header("content-type", "application/json")
            .body(body.to_string())
            .send()
            .await
            .map_err(|e| LlmError::Transport(format!("token refresh: {}", e.without_url())))?;
        let status = resp.status().as_u16();
        let answer = resp
            .text()
            .await
            .map_err(|e| LlmError::Transport(format!("token refresh: {}", e.without_url())))?;
        if !(200..300).contains(&status) {
            let code = refresh_error_code(&answer);
            let shown = code.as_deref().unwrap_or("no error code");
            if matches!(status, 408 | 429) || status >= 500 {
                return Err(LlmError::Api {
                    status,
                    kind: "token_refresh_error".into(),
                    message: format!("the token endpoint could not refresh the sign-in ({shown})"),
                    retry_after: None,
                });
            }
            return Err(sign_in_error(format!(
                "the sign-in in {name} could not be refreshed (HTTP {status}, {shown}): sign in \
                 again with `codex login`"
            )));
        }
        let v: Value = serde_json::from_str(&answer)
            .map_err(|_| LlmError::Transport("token refresh: the answer is not JSON".into()))?;
        let Some(access) = text(&v["access_token"]) else {
            return Err(LlmError::Transport(
                "token refresh: the answer has no access token".into(),
            ));
        };
        let id_token = text(&v["id_token"]);
        let new = Tokens {
            access: Secret::new(access),
            refresh: text(&v["refresh_token"]).map_or_else(|| from.refresh.clone(), Secret::new),
            last_refresh: Some(Utc::now()),
            ..from.clone()
        };

        let (file, old, fresh) = (self.file.clone(), from.clone(), new.clone());
        let stored =
            tokio::task::spawn_blocking(move || store(&file, &old, &fresh, id_token.as_deref()))
                .await
                .map_err(|e| config(format!("storing the refreshed sign-in: {e}")))
                .and_then(|r| r);
        match stored {
            Ok(Stored::Saved) => {
                st.unsaved = None;
                Ok(new)
            }
            // Someone else replaced the sign-in meanwhile: theirs is the current one.
            Ok(Stored::Changed(theirs)) => {
                st.unsaved = None;
                Ok(*theirs)
            }
            Err(e) => {
                // The message names the file and the I/O error, never a token.
                tracing::warn!("the refreshed sign-in could not be stored: {e}");
                st.unsaved = Some(Unsaved {
                    replaced: from.refresh,
                    tokens: new.clone(),
                });
                Ok(new)
            }
        }
    }
}

#[async_trait]
impl TokenSource for CodexAuth {
    async fn token(&self) -> Result<Secret, LlmError> {
        let mut st = self.state.lock().await;
        let mut t = self.current(&mut st)?;
        if t.needs_refresh(Utc::now()) {
            t = self.refresh(&mut st, t, "proactive_expiry").await?;
        }
        Ok(self.hand_out(&t))
    }

    fn origin(&self) -> String {
        format!("the Codex sign-in in {}", self.file.display())
    }

    fn headers(&self) -> Vec<(String, String)> {
        self.account
            .lock()
            .ok()
            .and_then(|a| a.clone())
            .map(|id| (ACCOUNT_HEADER.to_owned(), id))
            .into_iter()
            .collect()
    }

    async fn renew_rejected(&self, rejected: &Secret) -> Result<bool, LlmError> {
        let mut st = self.state.lock().await;
        let mut t = self.current(&mut st)?;
        // Another process may have refreshed since the rejected token was read.
        if t.access == *rejected {
            t = self.refresh(&mut st, t, "unauthorized_recovery").await?;
        }
        self.hand_out(&t);
        Ok(t.access != *rejected)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::*;

    /// A JWT-shaped token with the given `exp` (no signature worth the name).
    pub(crate) fn jwt(exp: i64, tag: &str) -> String {
        let b64 = |v: Value| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(v.to_string());
        format!(
            "{}.{}.sig-{tag}",
            b64(json!({"alg": "none"})),
            b64(json!({"exp": exp, "tag": tag}))
        )
    }

    pub(crate) fn far() -> i64 {
        Utc::now().timestamp() + 3600
    }

    pub(crate) fn past() -> i64 {
        Utc::now().timestamp() - 60
    }

    pub(crate) const REFRESH_OLD: &str = "rt-old-secret-0123456789";
    pub(crate) const REFRESH_NEW: &str = "rt-new-secret-9876543210";

    /// An `auth.json` as `codex login` writes it (format from the Codex source), with a
    /// field this client does not know.
    pub(crate) fn write_auth(dir: &Path, access: &str, refresh: &str) -> PathBuf {
        let file = dir.join("auth.json");
        let doc = json!({
            "auth_mode": "chatgpt",
            "OPENAI_API_KEY": null,
            "tokens": {
                "id_token": jwt(far(), "id-old"),
                "access_token": access,
                "refresh_token": refresh,
                "account_id": "acct-fixture-1",
                "login_owner_id": "owner-fixture",
            },
            "last_refresh": "2026-12-01T10:00:00.123456789Z",
            "agent_identity": "kept-as-is",
        });
        std::fs::write(&file, serde_json::to_vec_pretty(&doc).unwrap()).unwrap();
        set_mode(&file, 0o600);
        file
    }

    pub(crate) fn set_mode(file: &Path, mode: u32) {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(file, std::fs::Permissions::from_mode(mode)).unwrap();
        }
        #[cfg(not(unix))]
        let _ = (file, mode);
    }

    pub(crate) fn read_json(file: &Path) -> Value {
        serde_json::from_slice(&std::fs::read(file).unwrap()).unwrap()
    }

    /// A loopback token endpoint: answers each connection with the next `(status, body)`
    /// and returns the request bodies it received.
    pub(crate) async fn token_endpoint(
        answers: Vec<(u16, String)>,
    ) -> (String, tokio::task::JoinHandle<Vec<Value>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/oauth/token", listener.local_addr().unwrap());
        let served = tokio::spawn(async move {
            let mut seen = Vec::new();
            for (status, body) in answers {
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
                    assert!(head.starts_with("post /oauth/token "), "{head}");
                    assert!(head.contains("content-type: application/json"), "{head}");
                    let len: usize = head
                        .lines()
                        .find_map(|l| l.strip_prefix("content-length:"))
                        .map(|v| v.trim().parse().unwrap())
                        .unwrap();
                    if buf.len() >= end + 4 + len {
                        break serde_json::from_slice(&buf[end + 4..end + 4 + len]).unwrap();
                    }
                };
                seen.push(request);
                let head = format!(
                    "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: \
                     {}\r\nconnection: close\r\n\r\n",
                    body.len()
                );
                sock.write_all(head.as_bytes()).await.unwrap();
                sock.write_all(body.as_bytes()).await.unwrap();
                sock.shutdown().await.unwrap();
            }
            seen
        });
        (url, served)
    }

    pub(crate) fn refreshed(access: &str) -> String {
        json!({"access_token": access, "refresh_token": REFRESH_NEW, "id_token": jwt(far(), "id-new")})
            .to_string()
    }

    #[tokio::test]
    async fn a_valid_token_is_handed_out_with_its_account_and_never_shown() {
        let dir = tempfile::tempdir().unwrap();
        let access = jwt(far(), "a1");
        let file = write_auth(dir.path(), &access, REFRESH_OLD);
        // No endpoint: a refresh attempt would fail the test.
        let src = CodexAuth::new(&file)
            .unwrap()
            .with_token_url("http://127.0.0.1:1/oauth/token");
        assert!(src.headers().is_empty(), "nothing read yet");
        assert_eq!(src.token().await.unwrap().expose(), access);
        assert_eq!(
            src.headers(),
            [(ACCOUNT_HEADER.to_owned(), "acct-fixture-1".to_owned())]
        );
        let shown = format!("{src:?} {}", src.origin());
        assert!(
            !shown.contains(&access) && !shown.contains(REFRESH_OLD),
            "{shown}"
        );
        assert!(shown.contains("auth.json") && shown.contains("<redacted>"));
        // The file is read again every time: a sign-in Codex replaced is picked up.
        let other = jwt(far(), "a2");
        write_auth(dir.path(), &other, REFRESH_OLD);
        assert_eq!(src.token().await.unwrap().expose(), other);
    }

    #[tokio::test]
    async fn an_expired_token_is_refreshed_and_stored_like_codex_does() {
        let dir = tempfile::tempdir().unwrap();
        let old = jwt(past(), "old");
        let new = jwt(far(), "new");
        let file = write_auth(dir.path(), &old, REFRESH_OLD);
        let answer = refreshed(&new);
        // The id token the endpoint hands back, taken from its answer: building it again
        // later would give another `exp` once a second has passed.
        let id_new = serde_json::from_str::<Value>(&answer).unwrap()["id_token"].clone();
        let (url, served) = token_endpoint(vec![(200, answer)]).await;
        let src = CodexAuth::new(&file).unwrap().with_token_url(url);

        assert_eq!(src.token().await.unwrap().expose(), new);
        // The second call finds the stored token: the endpoint is not asked again.
        assert_eq!(src.token().await.unwrap().expose(), new);
        let seen = served.await.unwrap();
        assert_eq!(
            seen,
            [json!({
                "grant_type": "refresh_token",
                "client_id": CODEX_CLIENT_ID,
                "refresh_token": REFRESH_OLD,
                "refresh_reason": "proactive_expiry",
            })]
        );

        let doc = read_json(&file);
        assert_eq!(doc["tokens"]["access_token"], new.as_str());
        assert_eq!(doc["tokens"]["refresh_token"], REFRESH_NEW);
        assert_eq!(doc["tokens"]["id_token"], id_new);
        // Everything else is as Codex wrote it.
        assert_eq!(doc["tokens"]["account_id"], "acct-fixture-1");
        assert_eq!(doc["tokens"]["login_owner_id"], "owner-fixture");
        assert_eq!(doc["auth_mode"], "chatgpt");
        assert_eq!(doc["agent_identity"], "kept-as-is");
        assert!(doc["OPENAI_API_KEY"].is_null());
        let at = doc["last_refresh"].as_str().unwrap();
        let at = DateTime::parse_from_rfc3339(at).unwrap();
        assert!((Utc::now() - at.with_timezone(&Utc)).num_seconds() < 60);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&file).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        // The lock file is Codex's; no temporary file is left behind.
        let mut names: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(names, ["auth.json", "auth.lock"]);
    }

    #[tokio::test]
    async fn a_rejected_token_is_refreshed_once_unless_the_file_moved_on() {
        let dir = tempfile::tempdir().unwrap();
        let old = jwt(far(), "old");
        let new = jwt(far(), "new");
        let file = write_auth(dir.path(), &old, REFRESH_OLD);
        let (url, served) = token_endpoint(vec![(200, refreshed(&new))]).await;
        let src = CodexAuth::new(&file).unwrap().with_token_url(url);
        let rejected = src.token().await.unwrap();
        assert_eq!(rejected.expose(), old);
        assert!(src.renew_rejected(&rejected).await.unwrap());
        assert_eq!(src.token().await.unwrap().expose(), new);
        let seen = served.await.unwrap();
        assert_eq!(seen[0]["refresh_reason"], "unauthorized_recovery");
        assert_eq!(seen[0]["refresh_token"], REFRESH_OLD);

        // Codex refreshed in the meantime: its token is used, the endpoint is not asked.
        let theirs = jwt(far(), "theirs");
        write_auth(dir.path(), &theirs, "rt-theirs");
        assert!(src.renew_rejected(&Secret::new(new)).await.unwrap());
        assert_eq!(src.token().await.unwrap().expose(), theirs);
    }

    #[tokio::test]
    async fn refresh_failures_say_what_to_do_and_show_no_token() {
        let dir = tempfile::tempdir().unwrap();
        let old = jwt(past(), "old");
        let file = write_auth(dir.path(), &old, REFRESH_OLD);
        let (url, served) = token_endpoint(vec![
            // A server that echoes the refresh token into its error.
            (
                400,
                json!({"error": {"code": "refresh_token_reused", "message": format!("token {REFRESH_OLD} was used")}})
                    .to_string(),
            ),
            (503, "busy".to_owned()),
            (200, "{}".to_owned()),
        ])
        .await;
        let src = CodexAuth::new(&file).unwrap().with_token_url(url);

        let e = src.token().await.unwrap_err();
        assert!(
            matches!(&e, LlmError::Api { status: 401, kind, .. } if kind == "authentication_error"),
            "{e}"
        );
        assert!(!e.is_retryable() && !e.is_request_rejection());
        let msg = format!("{e} {e:?}");
        assert!(
            msg.contains("refresh_token_reused") && msg.contains("codex login"),
            "{msg}"
        );
        assert!(!msg.contains(REFRESH_OLD) && !msg.contains(&old), "{msg}");

        // The endpoint is down: worth another attempt.
        let e = src.token().await.unwrap_err();
        assert!(
            matches!(&e, LlmError::Api { status: 503, .. }) && e.is_retryable(),
            "{e}"
        );
        // An answer without a token.
        let e = src.token().await.unwrap_err();
        assert!(matches!(&e, LlmError::Transport(_)), "{e}");
        assert_eq!(served.await.unwrap().len(), 3);
        // Nothing was written.
        assert_eq!(read_json(&file)["tokens"]["refresh_token"], REFRESH_OLD);
    }

    #[tokio::test]
    async fn the_file_is_checked_before_it_is_trusted() {
        let dir = tempfile::tempdir().unwrap();
        let missing = CodexAuth::new(dir.path().join("auth.json")).unwrap();
        let e = missing.token().await.unwrap_err().to_string();
        assert!(
            e.contains("codex login") && e.contains("cli_auth_credentials_store"),
            "{e}"
        );

        let access = jwt(far(), "a1");
        let file = write_auth(dir.path(), &access, REFRESH_OLD);
        let src = CodexAuth::new(&file).unwrap();
        #[cfg(unix)]
        {
            set_mode(&file, 0o644);
            let e = src.token().await.unwrap_err().to_string();
            assert!(e.contains("group or others") && e.contains("644"), "{e}");
            assert!(!e.contains(&access));
            set_mode(&file, 0o600);
        }
        assert!(src.token().await.is_ok());

        // An API-key login is not a sign-in.
        std::fs::write(
            &file,
            r#"{"auth_mode":"apikey","OPENAI_API_KEY":"sk-fixture-secret"}"#,
        )
        .unwrap();
        let e = src.token().await.unwrap_err().to_string();
        assert!(
            e.contains("--provider openai") && !e.contains("sk-fixture-secret"),
            "{e}"
        );
        // Broken JSON is reported by position, not by content.
        std::fs::write(
            &file,
            format!("{{\"tokens\": {{\"access_token\": \"{access}\" oops"),
        )
        .unwrap();
        let e = src.token().await.unwrap_err().to_string();
        assert!(e.contains("not valid JSON") && !e.contains(&access), "{e}");

        // An expired sign-in in a file that cannot be replaced is not refreshed at all.
        #[cfg(unix)]
        {
            let old = jwt(past(), "old");
            let file = write_auth(dir.path(), &old, REFRESH_OLD);
            std::fs::hard_link(&file, dir.path().join("second-name")).unwrap();
            let src = CodexAuth::new(&file)
                .unwrap()
                .with_token_url("http://127.0.0.1:1/oauth/token");
            let e = src.token().await.unwrap_err();
            assert!(
                matches!(&e, LlmError::Config(m) if m.contains("hard-linked")),
                "{e}"
            );
        }
    }

    #[test]
    fn expiry_and_paths() {
        let now = Utc::now();
        let tokens = |access: &str, last: Option<DateTime<Utc>>| Tokens {
            access: Secret::new(access),
            refresh: Secret::new("r"),
            account_id: None,
            last_refresh: last,
            issuer: None,
            client_id: None,
        };
        assert!(!tokens(&jwt(now.timestamp() + 3600, "x"), None).needs_refresh(now));
        // Inside the five-minute window.
        assert!(tokens(&jwt(now.timestamp() + 200, "x"), None).needs_refresh(now));
        // No readable expiry: the age of the last refresh decides.
        assert!(!tokens("opaque", None).needs_refresh(now));
        assert!(!tokens("opaque", Some(now - chrono::Duration::days(2))).needs_refresh(now));
        assert!(tokens("opaque", Some(now - chrono::Duration::days(9))).needs_refresh(now));

        let env = |vars: &'static [(&str, &str)]| {
            move |k: &str| {
                vars.iter()
                    .find(|(n, _)| *n == k)
                    .map(|(_, v)| (*v).to_owned())
            }
        };
        assert_eq!(
            auth_file(&env(&[("HOME", "/home/dev")])),
            Some(PathBuf::from("/home/dev/.codex/auth.json"))
        );
        assert_eq!(
            auth_file(&env(&[
                ("HOME", "/home/dev"),
                (CODEX_HOME_ENV, "/srv/codex")
            ])),
            Some(PathBuf::from("/srv/codex/auth.json"))
        );
        assert_eq!(auth_file(&env(&[])), None);
        assert_eq!(
            refresh_error_code(r#"{"error":"invalid_grant","error_description":"x"}"#).as_deref(),
            Some("invalid_grant")
        );
        assert_eq!(refresh_error_code("<html>"), None);

        // The issuer recorded with the tokens is used, over HTTPS only.
        let src = CodexAuth::new("/nonexistent/auth.json").unwrap();
        let mut t = tokens("a", None);
        assert_eq!(src.endpoint(&t).unwrap(), DEFAULT_TOKEN_URL);
        t.issuer = Some("https://login.example/".into());
        assert_eq!(
            src.endpoint(&t).unwrap(),
            "https://login.example/oauth/token"
        );
        t.issuer = Some("http://login.example".into());
        assert!(src.endpoint(&t).is_err());
    }
}
