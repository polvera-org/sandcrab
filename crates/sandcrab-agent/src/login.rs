//! `/login`, `/logout` and `/model`: save a pasted API key after one cheap request has
//! accepted it, remove a saved key, pick a model from the provider's own list.
//!
//! The flows talk to the person through [`Prompter`] and to the provider through
//! [`Catalog`], so they run the same in the REPL, before a session when no key is set at
//! all, and in tests. Keys are saved by [`SettingsStore`] (mode 0600 under the state root).
//!
//! Pasted keys, and one sign-in: `chatgpt`, crab's own Sign in with ChatGPT
//! ([`crate::llm::siwc`]), where `/login chatgpt` opens the browser and `/logout chatgpt`
//! revokes the sign-in (`docs/design/agent-providers.md`, part C).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;

use crate::llm::anthropic;
use crate::llm::http::{client_builder, cut_message, error_body};
use crate::llm::opencode_go::{self, GoModel, GoUsage};
use crate::llm::provider::{
    ClientOptions, LOGIN_PROVIDERS, ProviderArg, ResolvedProvider, Secret, TokenSource,
    parse_provider,
};
use crate::llm::siwc::{self, Issuer, SignOut, SiwcAuth};
use crate::settings::SettingsStore;

/// How the flows ask and tell. `None` from an `ask`: the person cancelled (end of input,
/// Ctrl-C).
pub trait Prompter: Send {
    fn say(&mut self, text: &str);
    fn ask(&mut self, prompt: &str) -> Option<String>;
    /// Like [`Prompter::ask`], without showing what is typed.
    fn ask_secret(&mut self, prompt: &str) -> Option<String>;
}

/// Why the provider did not answer a check or a list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CatalogError {
    /// 401 or 403: the key is not accepted.
    Rejected(String),
    /// Anything else: the network, the server, a limit. Says nothing about the key.
    Failed(String),
}

impl std::fmt::Display for CatalogError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Rejected(m) | Self::Failed(m) => f.write_str(m),
        }
    }
}

/// What the flows ask a provider.
#[async_trait]
pub trait Catalog: Send + Sync + std::fmt::Debug {
    /// One cheap request that succeeds only with a valid key (no tokens are spent).
    async fn check_key(
        &self,
        provider: ProviderArg,
        base_url: &str,
        key: &Secret,
    ) -> Result<(), CatalogError>;

    /// The ids of the models the provider offers, sorted.
    async fn models(
        &self,
        provider: ProviderArg,
        base_url: &str,
        key: Option<&Secret>,
    ) -> Result<Vec<String>, CatalogError>;

    /// A short description of each model of the last [`Catalog::models`] answer (or of the
    /// built-in list, when that failed), by id: window and prices where the provider says.
    /// Empty for a provider that says nothing.
    async fn model_notes(
        &self,
        _provider: ProviderArg,
        _base_url: &str,
        _key: Option<&Secret>,
    ) -> HashMap<String, String> {
        HashMap::new()
    }

    /// The ids to offer when [`Catalog::models`] fails: a built-in list. `None`: there is
    /// none, and the failure ends the command.
    fn fallback_models(&self, _provider: ProviderArg) -> Option<Vec<String>> {
        None
    }

    /// The plan's usage meters (OpenCode Go).
    async fn usage(
        &self,
        provider: ProviderArg,
        _base_url: &str,
        _key: Option<&Secret>,
    ) -> Result<GoUsage, CatalogError> {
        Err(CatalogError::Failed(format!(
            "not available for {}",
            provider.name()
        )))
    }
}

/// Largest model list read.
const LIST_MAX_BYTES: usize = 16 * 1024 * 1024;
/// Pages of the Anthropic model list read at most.
const ANTHROPIC_PAGES_MAX: usize = 20;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// [`Catalog`] over HTTP: the Anthropic API's `GET /v1/models`, the OpenAI-style
/// `GET <base>/models`, and dedicated key checks for providers with public model lists.
#[derive(Debug, Clone)]
pub struct HttpCatalog {
    http: reqwest::Client,
    /// The last live list of OpenCode Go models (fetched on demand, kept for the process).
    go: Arc<Mutex<Option<GoCache>>>,
}

/// The live Go list, with what it was read with: a list read with another key or from
/// another address is not reused.
#[derive(Debug)]
struct GoCache {
    url: String,
    key: Option<Secret>,
    models: Vec<GoModel>,
}

impl HttpCatalog {
    pub fn new() -> anyhow::Result<Self> {
        Ok(Self {
            http: client_builder().timeout(REQUEST_TIMEOUT).build()?,
            go: Arc::default(),
        })
    }

    /// The Go models of the key: the cached live list, else `GET /v1/models` (cached when
    /// it answers with models).
    async fn go_models(
        &self,
        base_url: &str,
        key: Option<&Secret>,
    ) -> Result<Vec<GoModel>, CatalogError> {
        let url = opencode_go::models_url(base_url);
        if let Some(c) = self.go.lock().unwrap().as_ref()
            && c.url == url
            && c.key.as_ref() == key
        {
            return Ok(c.models.clone());
        }
        let list = self.get(ProviderArg::OpencodeGo, &url, key).await?;
        let models = opencode_go::parse_models(&list);
        if models.is_empty() {
            return Err(CatalogError::Failed(format!(
                "{url}: no chat models in the answer"
            )));
        }
        // The session's context window reads the same list.
        opencode_go::remember_windows(&url, &models);
        *self.go.lock().unwrap() = Some(GoCache {
            url,
            key: key.cloned(),
            models: models.clone(),
        });
        Ok(models)
    }

    async fn get(
        &self,
        provider: ProviderArg,
        url: &str,
        key: Option<&Secret>,
    ) -> Result<serde_json::Value, CatalogError> {
        let redact = |s: String| key.map_or_else(|| s.clone(), |k| k.redact(&s));
        let mut req = self.http.get(url);
        if let Some(k) = key {
            req = if provider == ProviderArg::Anthropic {
                req.header("x-api-key", k.expose())
                    .header("anthropic-version", anthropic::API_VERSION)
            } else {
                req.bearer_auth(k.expose())
            };
        }
        if provider == ProviderArg::Chatgpt {
            req = req.header("originator", crate::names::NAME);
        }
        let mut resp = req
            .send()
            .await
            .map_err(|e| CatalogError::Failed(redact(format!("{url}: {e}"))))?;
        let status = resp.status();
        if !status.is_success() {
            let body = cut_message(&redact(error_body(&mut resp).await));
            if status.as_u16() == 403
                && provider == ProviderArg::OpencodeGo
                && body.to_ascii_lowercase().contains("entitlementerror")
            {
                return Err(CatalogError::Rejected(
                    opencode_go::ENTITLEMENT_MESSAGE.to_owned(),
                ));
            }
            let m = format!("{url} answered {status}: {}", body.trim());
            return Err(match status.as_u16() {
                401 | 403 => CatalogError::Rejected(m),
                _ => CatalogError::Failed(m),
            });
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = resp
            .chunk()
            .await
            .map_err(|e| CatalogError::Failed(redact(format!("{url}: {e}"))))?
        {
            if bytes.len() + chunk.len() > LIST_MAX_BYTES {
                return Err(CatalogError::Failed(format!(
                    "{url}: the answer is larger than {LIST_MAX_BYTES} bytes"
                )));
            }
            bytes.extend_from_slice(&chunk);
        }
        serde_json::from_slice(&bytes)
            .map_err(|e| CatalogError::Failed(format!("{url}: not JSON: {e}")))
    }
}

/// The ChatGPT plan's list: `{"models": [{"slug", "visibility", ...}]}`, the ones shown in a
/// picker (`visibility: "list"`).
fn plan_slugs(v: &serde_json::Value) -> impl Iterator<Item = String> + '_ {
    v["models"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|m| m["visibility"] == "list")
        .filter_map(|m| m["slug"].as_str().map(str::to_owned))
}

fn ids(v: &serde_json::Value) -> impl Iterator<Item = String> + '_ {
    v["data"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|m| m["id"].as_str().map(str::to_owned))
}

#[async_trait]
impl Catalog for HttpCatalog {
    async fn check_key(
        &self,
        provider: ProviderArg,
        base_url: &str,
        key: &Secret,
    ) -> Result<(), CatalogError> {
        let path = match provider {
            ProviderArg::Openrouter => "/key",
            // SubQ's model list returns 200 even with an invalid key. The files
            // list requires authentication and costs no generation tokens.
            ProviderArg::Subq => "/files?limit=1",
            // Go's model list is public (it answers without a key); the usage meters are
            // the key's own.
            ProviderArg::OpencodeGo => {
                return self
                    .get(provider, &opencode_go::usage_url(base_url), Some(key))
                    .await
                    .map(|_| ());
            }
            _ => return self.models(provider, base_url, Some(key)).await.map(|_| ()),
        };
        let url = format!("{}{path}", base_url.trim_end_matches('/'));
        self.get(provider, &url, Some(key)).await.map(|_| ())
    }

    async fn models(
        &self,
        provider: ProviderArg,
        base_url: &str,
        key: Option<&Secret>,
    ) -> Result<Vec<String>, CatalogError> {
        let base = base_url.trim_end_matches('/');
        let mut out = Vec::new();
        match provider {
            ProviderArg::Chatgpt => {
                let list = self.get(provider, &format!("{base}/models"), key).await?;
                out.extend(plan_slugs(&list));
            }
            ProviderArg::Anthropic => {
                let mut after: Option<String> = None;
                for _ in 0..ANTHROPIC_PAGES_MAX {
                    let mut url = format!("{base}/v1/models?limit=1000");
                    if let Some(a) = &after {
                        url.push_str(&format!("&after_id={a}"));
                    }
                    let page = self.get(provider, &url, key).await?;
                    out.extend(ids(&page));
                    after = page["last_id"].as_str().map(str::to_owned);
                    if page["has_more"] != serde_json::Value::Bool(true) || after.is_none() {
                        break;
                    }
                }
            }
            ProviderArg::OpencodeGo => {
                out.extend(
                    self.go_models(base_url, key)
                        .await?
                        .into_iter()
                        .map(|m| m.id),
                );
            }
            _ => {
                let list = self.get(provider, &format!("{base}/models"), key).await?;
                out.extend(ids(&list));
            }
        }
        out.sort();
        out.dedup();
        Ok(out)
    }

    async fn model_notes(
        &self,
        provider: ProviderArg,
        base_url: &str,
        key: Option<&Secret>,
    ) -> HashMap<String, String> {
        if provider != ProviderArg::OpencodeGo {
            return HashMap::new();
        }
        // The live list when `models` has just read it (no request here); else the
        // built-in one.
        let url = opencode_go::models_url(base_url);
        let live = self
            .go
            .lock()
            .unwrap()
            .as_ref()
            .filter(|c| c.url == url && c.key.as_ref() == key)
            .map(|c| c.models.clone());
        let models = live.unwrap_or_else(opencode_go::static_models);
        models
            .into_iter()
            .map(|m| {
                let note = m.describe();
                (m.id, note)
            })
            .collect()
    }

    fn fallback_models(&self, provider: ProviderArg) -> Option<Vec<String>> {
        (provider == ProviderArg::OpencodeGo).then(|| {
            let mut ids: Vec<String> = opencode_go::static_models()
                .into_iter()
                .map(|m| m.id)
                .collect();
            ids.sort();
            ids
        })
    }

    async fn usage(
        &self,
        provider: ProviderArg,
        base_url: &str,
        key: Option<&Secret>,
    ) -> Result<GoUsage, CatalogError> {
        if provider != ProviderArg::OpencodeGo {
            return Err(CatalogError::Failed(format!(
                "not available for {}",
                provider.name()
            )));
        }
        let v = self
            .get(provider, &opencode_go::usage_url(base_url), key)
            .await?;
        Ok(opencode_go::parse_usage(&v))
    }
}

/// What `/usage` and `crab usage` (`command`) print for `provider`: the plan's meters
/// (OpenCode Go). `Err`: the text to report as a failure, also for a provider that has no
/// plan meters.
pub async fn usage_report(
    command: &str,
    catalog: &dyn Catalog,
    provider: ProviderArg,
    base_url: &str,
    key: Option<&Secret>,
) -> Result<String, String> {
    if provider != ProviderArg::OpencodeGo {
        return Err(format!("{command}: not available for {}", provider.name()));
    }
    match catalog.usage(provider, base_url, key).await {
        Ok(u) => Ok(opencode_go::format_usage(&u, chrono::Utc::now())),
        Err(e) => Err(format!("{command}: could not be read: {e}")),
    }
}

/// What the REPL commands need besides the terminal. Built by the command line only.
#[derive(Debug, Clone)]
pub struct Account {
    pub store: SettingsStore,
    pub catalog: Arc<dyn Catalog>,
    /// The provider the session runs on, as it is now (`/login` and `/model` change it).
    pub resolved: ResolvedProvider,
    pub options: ClientOptions,
    /// The client the engine calls; `/login` and `/model` switch what is behind it.
    pub switch: Arc<crate::acp::llm::SwitchLlm>,
}

impl Account {
    /// The address a provider's key is checked at: the session's own for its provider
    /// (it may come from `--base-url`), else the provider's default.
    #[must_use]
    pub fn base_url(&self, p: ProviderArg) -> String {
        if p == self.resolved.provider {
            self.resolved.base_url.clone()
        } else {
            p.default_base_url().unwrap_or_default().to_owned()
        }
    }
}

/// A key `/login` checked and saved, or a ChatGPT sign-in (no key: the tokens stay in
/// their file).
#[derive(Debug, Clone)]
pub struct LoggedIn {
    pub provider: ProviderArg,
    pub key: Option<Secret>,
}

/// What `/login` offers: the providers with a key, and `chatgpt`, which signs in.
fn login_choices() -> Vec<ProviderArg> {
    let mut c = LOGIN_PROVIDERS.to_vec();
    c.push(ProviderArg::Chatgpt);
    c
}

/// The credential a model list is read with: the key, or for `chatgpt` the access token
/// of the sign-in (refreshed when due).
pub async fn list_credential(r: &ResolvedProvider) -> Result<Option<Secret>, String> {
    match (&r.chatgpt_file, &r.key) {
        (Some(file), _) => {
            let auth = SiwcAuth::new(file, Issuer::openai()).map_err(|e| e.to_string())?;
            auth.token().await.map(Some).map_err(|e| e.to_string())
        }
        (None, key) => Ok(key.clone()),
    }
}

/// `/login chatgpt` and `crab login chatgpt`: Sign in with ChatGPT in the browser, then make
/// `chatgpt` the default provider. `Ok(None)`: not signed in (said why).
pub async fn login_chatgpt(
    p: &mut dyn Prompter,
    store: &SettingsStore,
    issuer: &Issuer,
    open_browser: bool,
) -> anyhow::Result<Option<LoggedIn>> {
    let res = {
        let mut say = |t: &str| p.say(t);
        siwc::sign_in(issuer, store.dir(), open_browser, &mut say).await
    };
    match res {
        Ok(done) => {
            store.update(|s| s.provider = Some(ProviderArg::Chatgpt.name().to_owned()))?;
            // The account, so that a sign-in to another account than intended is seen.
            let who = match &done.email {
                Some(email) => format!(" as {email}"),
                None => " (the sign-in names no email)".to_owned(),
            };
            p.say(&format!(
                "signed in with ChatGPT{who}; the sign-in is saved in {} (readable by you only); \
                 chatgpt is the default provider",
                done.file.display()
            ));
            Ok(Some(LoggedIn {
                provider: ProviderArg::Chatgpt,
                key: None,
            }))
        }
        Err(e) => {
            p.say(&format!("not signed in: {e}"));
            Ok(None)
        }
    }
}

fn pick_provider(
    p: &mut dyn Prompter,
    given: Option<&str>,
    choices: &[ProviderArg],
    saved: &[String],
) -> Option<ProviderArg> {
    let answer = match given {
        Some(g) => g.to_owned(),
        None => {
            for (i, c) in choices.iter().enumerate() {
                let mark = if saved.iter().any(|s| s == c.name()) {
                    "  (key saved)"
                } else {
                    ""
                };
                let label = if c.label().eq_ignore_ascii_case(c.name()) {
                    String::new()
                } else {
                    format!("  ({})", c.label())
                };
                p.say(&format!("  {}  {}{label}{mark}", i + 1, c.name()));
            }
            p.ask("provider (number or name; empty cancels)› ")?
        }
    };
    let answer = answer.trim();
    if answer.is_empty() {
        return None;
    }
    let chosen = answer
        .parse::<usize>()
        .ok()
        .and_then(|n| n.checked_sub(1))
        .and_then(|i| choices.get(i).copied())
        .or_else(|| parse_provider(answer).ok().filter(|c| choices.contains(c)));
    if chosen.is_none() {
        let names: Vec<&str> = choices.iter().map(|c| c.name()).collect();
        // Not repeated: it may be a key pasted one question too early.
        p.say(&format!("that is not one of {}", names.join(", ")));
    }
    chosen
}

/// `/login [provider]`: list the providers, take a pasted key, check it with one cheap
/// request, save it and make the provider the default. A key the provider refuses, or one
/// that could not be checked, is not saved. `Ok(None)`: nothing was saved.
pub async fn login(
    p: &mut dyn Prompter,
    store: &SettingsStore,
    catalog: &dyn Catalog,
    base_url: &(dyn Fn(ProviderArg) -> String + Sync),
    given: Option<&str>,
) -> anyhow::Result<Option<LoggedIn>> {
    login_with_browser(p, store, catalog, base_url, given, true).await
}

/// [`login`], where a `chatgpt` sign-in, named or picked from the list, opens the browser
/// only when `open_browser` (`crab login --no-browser` prints the URL alone).
pub async fn login_with_browser(
    p: &mut dyn Prompter,
    store: &SettingsStore,
    catalog: &dyn Catalog,
    base_url: &(dyn Fn(ProviderArg) -> String + Sync),
    given: Option<&str>,
    open_browser: bool,
) -> anyhow::Result<Option<LoggedIn>> {
    let mut saved = store.saved_key_providers()?;
    if store.chatgpt_path().exists() {
        saved.push(ProviderArg::Chatgpt.name().to_owned());
    }
    let Some(provider) = pick_provider(p, given, &login_choices(), &saved) else {
        return Ok(None);
    };
    if provider == ProviderArg::Chatgpt {
        return login_chatgpt(p, store, &Issuer::openai(), open_browser).await;
    }
    let Some(key) = p.ask_secret(&format!(
        "paste the {} API key (not shown; empty cancels)› ",
        provider.name()
    )) else {
        return Ok(None);
    };
    let key = Secret::new(key.trim());
    if key.expose().is_empty() {
        p.say("cancelled; nothing saved");
        return Ok(None);
    }
    let url = base_url(provider);
    p.say(&format!("checking the key at {url}…"));
    match catalog.check_key(provider, &url, &key).await {
        Ok(()) => {}
        Err(CatalogError::Rejected(m)) => {
            p.say(&format!(
                "{} refused the key ({m}); nothing saved",
                provider.name()
            ));
            return Ok(None);
        }
        Err(CatalogError::Failed(m)) => {
            p.say(&format!(
                "the key could not be checked ({m}); nothing saved"
            ));
            return Ok(None);
        }
    }
    store.set_key(provider, &key)?;
    store.update(|s| s.provider = Some(provider.name().to_owned()))?;
    p.say(&format!(
        "key saved in {} (readable by you only); {} is the default provider",
        store.credentials_path().display(),
        provider.name()
    ));
    if std::env::var(provider.default_key_env()).is_ok_and(|v| !v.trim().is_empty()) {
        p.say(&format!(
            "note: ${} is set in the environment and comes before the saved key",
            provider.default_key_env()
        ));
    }
    Ok(Some(LoggedIn {
        provider,
        key: Some(key),
    }))
}

/// `/logout [provider]`: remove a saved key, or for `chatgpt` revoke the sign-in and delete
/// it (and the default provider, when it was that one). `Ok(None)`: nothing was removed.
pub async fn logout(
    p: &mut dyn Prompter,
    store: &SettingsStore,
    issuer: &Issuer,
    given: Option<&str>,
) -> anyhow::Result<Option<ProviderArg>> {
    let mut saved = store.saved_key_providers()?;
    if store.chatgpt_path().exists() {
        saved.push(ProviderArg::Chatgpt.name().to_owned());
    }
    let choices: Vec<ProviderArg> = saved
        .iter()
        .filter_map(|s| parse_provider(s).ok())
        .collect();
    if choices.is_empty() {
        p.say(&format!(
            "no key is saved ({}) and there is no ChatGPT sign-in",
            store.credentials_path().display()
        ));
        return Ok(None);
    }
    let Some(provider) = pick_provider(p, given, &choices, &saved) else {
        return Ok(None);
    };
    if provider == ProviderArg::Chatgpt {
        match siwc::sign_out(issuer, &store.chatgpt_path()).await? {
            SignOut::NotSignedIn => {
                p.say("there is no ChatGPT sign-in");
                return Ok(None);
            }
            SignOut::Revoked => p.say("the ChatGPT sign-in is revoked and deleted"),
            SignOut::NotRevoked(why) => p.say(&format!(
                "the ChatGPT sign-in is deleted here, but could not be revoked ({why}); it \
                 expires on its own, or remove crab's access in your ChatGPT settings"
            )),
        }
        store.update(|s| {
            if s.provider.as_deref() == Some(provider.name()) {
                s.provider = None;
            }
        })?;
        return Ok(Some(provider));
    }
    store.remove_key(provider)?;
    store.update(|s| {
        if s.provider.as_deref() == Some(provider.name()) {
            s.provider = None;
        }
    })?;
    p.say(&format!("the saved key of {} is removed", provider.name()));
    Ok(Some(provider))
}

/// Most models listed at once by `/model`.
pub const MODELS_SHOWN: usize = 40;

/// `/model [text]`: the provider's models (those containing `text`), numbered; the answer
/// is a number or an id from the list. An exact id as `text` is taken at once. `Ok(None)`:
/// nothing picked.
pub async fn pick_model(
    p: &mut dyn Prompter,
    catalog: &dyn Catalog,
    provider: ProviderArg,
    base_url: &str,
    key: Option<&Secret>,
    current: &str,
    filter: Option<&str>,
) -> Option<String> {
    let all = match catalog.models(provider, base_url, key).await {
        Ok(all) if !all.is_empty() => all,
        Ok(_) => {
            p.say(&format!("{} lists no models", provider.name()));
            return None;
        }
        Err(e) => match catalog.fallback_models(provider) {
            // One line, then the built-in list: the live one is only an improvement.
            Some(built_in) => {
                p.say(&format!(
                    "the live model list could not be read ({e}); showing the built-in list of \
                     {} (ids and prices change: try /model again later)",
                    provider.name()
                ));
                built_in
            }
            None => {
                p.say(&format!("the model list could not be read: {e}"));
                return None;
            }
        },
    };
    let notes = catalog.model_notes(provider, base_url, key).await;
    let filter = filter.map(str::trim).filter(|f| !f.is_empty());
    if let Some(f) = filter
        && all.iter().any(|m| m == f)
    {
        return Some(f.to_owned());
    }
    let shown: Vec<&String> = match filter {
        Some(f) => {
            let f = f.to_ascii_lowercase();
            all.iter()
                .filter(|m| m.to_ascii_lowercase().contains(&f))
                .collect()
        }
        None => all.iter().collect(),
    };
    if shown.is_empty() {
        p.say(&format!(
            "no model of {} contains `{}`",
            provider.name(),
            filter.unwrap_or_default()
        ));
        return None;
    }
    for (i, m) in shown.iter().take(MODELS_SHOWN).enumerate() {
        let mark = if *m == current { "  (current)" } else { "" };
        let note = notes.get(*m).map_or(String::new(), |n| format!("  {n}"));
        p.say(&format!("  {:>2}  {m}{note}{mark}", i + 1));
    }
    if shown.len() > MODELS_SHOWN {
        p.say(&format!(
            "  … and {} more: narrow the list with a filter (`/model <text>` in a session)",
            shown.len() - MODELS_SHOWN
        ));
    }
    let answer = p.ask("model (number or id; empty cancels)› ")?;
    let answer = answer.trim();
    if answer.is_empty() {
        return None;
    }
    let picked = answer
        .parse::<usize>()
        .ok()
        .and_then(|n| n.checked_sub(1))
        .and_then(|i| shown.iter().take(MODELS_SHOWN).nth(i).map(|m| (*m).clone()))
        .or_else(|| all.iter().find(|m| *m == answer).cloned());
    if picked.is_none() {
        p.say(&format!(
            "`{answer}` is not in the list of {}",
            provider.name()
        ));
    }
    picked
}

/// The model of a start that has none: the provider has no default and neither a flag, a
/// variable nor a saved choice names one. Asks like `/model` (a filter first, since a
/// provider may list hundreds), saves the pick as the provider's default model and returns
/// it. `Ok(None)`: the person cancelled (Ctrl-C or Ctrl-D at any question, or an empty
/// answer to another filter).
pub async fn choose_start_model(
    p: &mut dyn Prompter,
    catalog: &dyn Catalog,
    store: &SettingsStore,
    r: &ResolvedProvider,
) -> anyhow::Result<Option<String>> {
    p.say(&format!(
        "{} has no default model: pick one from its list at {} (the same as /model in a \
         session). An empty answer stops.",
        r.provider.name(),
        r.base_url
    ));
    // Ctrl-C or Ctrl-D here stops before the list is asked for.
    let Some(first) = p.ask("filter the list (text, or Enter for all)› ") else {
        return Ok(None);
    };
    let credential = match list_credential(r).await {
        Ok(c) => c,
        Err(e) => {
            p.say(&format!("the model list could not be read: {e}"));
            return Ok(None);
        }
    };
    let mut filter = Some(first.trim().to_owned());
    let id = loop {
        if let Some(id) = pick_model(
            p,
            catalog,
            r.provider,
            &r.base_url,
            credential.as_ref(),
            "",
            filter.as_deref(),
        )
        .await
        {
            break id;
        }
        // Nothing picked: a list that could not be read ends here; otherwise another
        // filter may find it.
        match p.ask("another filter (empty stops)› ") {
            Some(f) if !f.trim().is_empty() => filter = Some(f.trim().to_owned()),
            _ => return Ok(None),
        }
    };
    store.update(|s| {
        s.models.insert(r.provider.name().to_owned(), id.clone());
    })?;
    Ok(Some(id))
}

/// Read one line from the terminal without echoing it (stdin not a terminal: a plain
/// line). `None` at the end of input.
pub fn read_secret_line(prompt: &str) -> Option<String> {
    use std::io::{BufRead as _, Write as _};
    let stdin = std::io::stdin();
    let mut err = std::io::stderr();
    let _ = write!(err, "{prompt}");
    let _ = err.flush();
    let saved = rustix::termios::tcgetattr(&stdin).ok();
    if let Some(t) = &saved {
        let mut quiet = t.clone();
        quiet.local_modes.remove(rustix::termios::LocalModes::ECHO);
        let _ = rustix::termios::tcsetattr(&stdin, rustix::termios::OptionalActions::Now, &quiet);
    }
    let mut line = String::new();
    let read = stdin.lock().read_line(&mut line);
    if let Some(t) = &saved {
        let _ = rustix::termios::tcsetattr(&stdin, rustix::termios::OptionalActions::Now, t);
        let _ = writeln!(err);
    }
    match read {
        Ok(0) | Err(_) => None,
        Ok(_) => Some(line.trim_end_matches(['\r', '\n']).to_owned()),
    }
}

/// [`Prompter`] on the terminal: questions through the line editor (without history),
/// secrets with echo off, messages on stderr. Blocks the calling thread while it waits for
/// the person, so it is used from a multi-threaded runtime only (`block_in_place`).
pub struct TermPrompter<'a> {
    pub ed: &'a mut rustyline::DefaultEditor,
}

impl Prompter for TermPrompter<'_> {
    fn say(&mut self, text: &str) {
        eprintln!("{text}");
    }

    fn ask(&mut self, prompt: &str) -> Option<String> {
        tokio::task::block_in_place(|| self.ed.readline(prompt).ok())
    }

    fn ask_secret(&mut self, prompt: &str) -> Option<String> {
        tokio::task::block_in_place(|| read_secret_line(prompt))
    }
}

/// Is `line` the command `name`, alone or with an argument? Returns the argument.
#[must_use]
pub fn command_arg<'l>(line: &'l str, name: &str) -> Option<Option<&'l str>> {
    let rest = line.strip_prefix(name)?;
    if rest.is_empty() {
        return Some(None);
    }
    rest.starts_with(char::is_whitespace)
        .then(|| Some(rest.trim()).filter(|r| !r.is_empty()))
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    use super::*;

    /// Scripted answers; everything said is kept.
    #[derive(Default)]
    struct Script {
        answers: VecDeque<Option<&'static str>>,
        said: Vec<String>,
        asked_secret: usize,
    }

    impl Script {
        fn new(answers: &[Option<&'static str>]) -> Self {
            Self {
                answers: answers.iter().copied().collect(),
                ..Self::default()
            }
        }
        fn text(&self) -> String {
            self.said.join("\n")
        }
    }

    impl Prompter for Script {
        fn say(&mut self, text: &str) {
            self.said.push(text.to_owned());
        }
        fn ask(&mut self, prompt: &str) -> Option<String> {
            self.said.push(prompt.to_owned());
            self.answers.pop_front().flatten().map(str::to_owned)
        }
        fn ask_secret(&mut self, prompt: &str) -> Option<String> {
            self.asked_secret += 1;
            self.ask(prompt)
        }
    }

    /// One request as the fake provider saw it.
    #[derive(Debug, Clone)]
    struct Seen {
        line: String,
        head: String,
    }

    /// A provider on loopback: `route(path, head)` gives the status and body.
    async fn provider(
        route: fn(&str, &str) -> (u16, String),
    ) -> (String, Arc<std::sync::Mutex<Vec<Seen>>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let seen: Arc<std::sync::Mutex<Vec<Seen>>> = Arc::default();
        let log = seen.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    return;
                };
                let mut buf = Vec::new();
                let head = loop {
                    let mut chunk = [0u8; 4096];
                    let n = sock.read(&mut chunk).await.unwrap();
                    if n == 0 {
                        break None;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    if let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        break Some(String::from_utf8_lossy(&buf[..end]).into_owned());
                    }
                };
                let Some(head) = head else { continue };
                let line = head.lines().next().unwrap_or_default().to_owned();
                let path = line.split(' ').nth(1).unwrap_or_default().to_owned();
                let (status, body) = route(&path, &head.to_ascii_lowercase());
                log.lock().unwrap().push(Seen { line, head });
                let resp = format!(
                    "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: \
                     {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                sock.write_all(resp.as_bytes()).await.unwrap();
            }
        });
        (url, seen)
    }

    const GOOD: &str = "sk-good-key";

    fn openai_like(path: &str, head: &str) -> (u16, String) {
        if !head.contains(&format!("authorization: bearer {GOOD}")) {
            return (401, r#"{"error":{"message":"bad key sk-bad-key"}}"#.into());
        }
        match path {
            "/v1/models" => (
                200,
                r#"{"object":"list","data":[{"id":"zeta-1"},{"id":"alpha-2"},{"id":"alpha-1"}]}"#
                    .into(),
            ),
            "/v1/key" => (200, r#"{"data":{"label":"k"}}"#.into()),
            _ => (404, "{}".into()),
        }
    }

    fn anthropic_like(path: &str, head: &str) -> (u16, String) {
        if !head.contains(&format!("x-api-key: {GOOD}")) || !head.contains("anthropic-version") {
            return (401, r#"{"type":"error"}"#.into());
        }
        if path.contains("after_id=m2") {
            return (
                200,
                r#"{"data":[{"id":"m3"}],"has_more":false,"last_id":"m3"}"#.into(),
            );
        }
        (
            200,
            r#"{"data":[{"id":"m1"},{"id":"m2"}],"has_more":true,"last_id":"m2"}"#.into(),
        )
    }

    fn store() -> (tempfile::TempDir, SettingsStore) {
        let dir = tempfile::tempdir().unwrap();
        let s = SettingsStore::new(dir.path());
        (dir, s)
    }

    #[tokio::test]
    async fn login_checks_the_key_then_saves_it_privately() {
        let (url, seen) = provider(openai_like).await;
        let (_d, store) = store();
        let cat = HttpCatalog::new().unwrap();
        let base = format!("{url}/v1");
        let base_url = |_: ProviderArg| base.clone();
        // The list, then the choice by number (openai is the second), then the key.
        let mut p = Script::new(&[Some("2"), Some("  sk-good-key ")]);
        let done = login(&mut p, &store, &cat, &base_url, None)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(done.provider, ProviderArg::Openai);
        assert_eq!(p.asked_secret, 1);
        let text = p.text();
        for name in ["anthropic", "openai", "opencode-go", "openrouter"] {
            assert!(text.contains(name), "{text}");
        }
        assert!(text.contains("key saved in"), "{text}");
        assert!(!text.contains(GOOD), "{text}");
        // One cheap request, with the key.
        let first = seen.lock().unwrap().clone();
        assert_eq!(first.len(), 1, "{first:?}");
        assert_eq!(first[0].line, "GET /v1/models HTTP/1.1");
        // Saved, 0600, and the provider is the default now.
        let saved = store.saved().unwrap();
        assert_eq!(saved.key(ProviderArg::Openai).unwrap().expose(), GOOD);
        assert_eq!(saved.provider, Some(ProviderArg::Openai));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(store.credentials_path())
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }

        // OpenRouter is checked at /key (its model list proves nothing).
        let mut p = Script::new(&[Some(GOOD)]);
        login(&mut p, &store, &cat, &base_url, Some("openrouter"))
            .await
            .unwrap()
            .unwrap();
        let last = url_last(&seen);
        assert_eq!(last, "GET /v1/key HTTP/1.1");
        let saved = store.saved().unwrap();
        assert_eq!(saved.provider, Some(ProviderArg::Openrouter));
        assert!(saved.key(ProviderArg::Openai).is_some());
    }

    #[tokio::test]
    async fn subq_login_checks_bearer_key_and_lists_models() {
        let (url, seen) = provider(|path, head| match path {
            "/v1/models" => (
                200,
                r#"{"object":"list","data":[{"id":"subq-savant-1.4"}]}"#.into(),
            ),
            "/v1/files?limit=1" if head.contains(&format!("authorization: bearer {GOOD}")) => (
                200,
                r#"{"object":"list","data":[],"has_more":false}"#.into(),
            ),
            "/v1/files?limit=1" => (
                401,
                r#"{"error":{"code":"invalid_api_key","message":"bad key sk-bad-key"}}"#.into(),
            ),
            _ => (404, "{}".into()),
        })
        .await;
        let (_d, store) = store();
        let cat = HttpCatalog::new().unwrap();
        let base = format!("{url}/v1");
        let base_url = |_: ProviderArg| base.clone();

        let mut rejected = Script::new(&[Some("subq"), Some("sk-bad-key")]);
        assert!(
            login(&mut rejected, &store, &cat, &base_url, None)
                .await
                .unwrap()
                .is_none()
        );
        assert!(rejected.text().contains("refused the key"));
        assert!(!rejected.text().contains("sk-bad-key"));
        assert!(!store.credentials_path().exists());

        let mut prompt = Script::new(&[Some("subq"), Some(GOOD)]);
        let logged = login(&mut prompt, &store, &cat, &base_url, None)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(logged.provider.name(), "subq");
        assert!(
            prompt
                .text()
                .lines()
                .any(|line| line.trim().ends_with("subq"))
        );
        assert_eq!(prompt.asked_secret, 1);
        let saved = store.saved().unwrap();
        assert_eq!(saved.provider, Some(logged.provider));
        let key = saved.key(logged.provider).unwrap();
        assert_eq!(key.expose(), GOOD);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(store.credentials_path())
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }

        let mut prompt = Script::new(&[Some("1")]);
        assert_eq!(
            pick_model(
                &mut prompt,
                &cat,
                logged.provider,
                &base,
                Some(key),
                "",
                None
            )
            .await
            .as_deref(),
            Some("subq-savant-1.4")
        );
        {
            let requests = seen.lock().unwrap();
            assert_eq!(requests.len(), 3);
            assert_eq!(requests[0].line, "GET /v1/files?limit=1 HTTP/1.1");
            assert_eq!(requests[1].line, "GET /v1/files?limit=1 HTTP/1.1");
            assert_eq!(requests[2].line, "GET /v1/models HTTP/1.1");
            assert!(
                requests[2]
                    .head
                    .to_ascii_lowercase()
                    .contains(&format!("authorization: bearer {GOOD}"))
            );
        }
        assert_eq!(
            logout(&mut prompt, &store, &Issuer::openai(), Some("subq"))
                .await
                .unwrap(),
            Some(logged.provider)
        );
        assert!(store.saved().unwrap().key(logged.provider).is_none());
    }

    fn url_last(seen: &std::sync::Mutex<Vec<Seen>>) -> String {
        seen.lock().unwrap().last().unwrap().line.clone()
    }

    #[tokio::test]
    async fn a_rejected_key_is_not_saved() {
        let (url, _) = provider(openai_like).await;
        let (_d, store) = store();
        let cat = HttpCatalog::new().unwrap();
        let base = format!("{url}/v1");
        let base_url = |_: ProviderArg| base.clone();
        let mut p = Script::new(&[Some("sk-bad-key")]);
        let done = login(&mut p, &store, &cat, &base_url, Some("openrouter"))
            .await
            .unwrap();
        assert!(done.is_none());
        let text = p.text();
        assert!(
            text.contains("refused the key") && text.contains("nothing saved"),
            "{text}"
        );
        // The server echoed the key: it is not repeated.
        assert!(!text.contains("sk-bad-key"), "{text}");
        assert!(!store.credentials_path().exists());
        assert_eq!(store.load().unwrap().provider, None);

        // A provider that cannot be reached: not checked, not saved.
        let nowhere = |_: ProviderArg| "http://127.0.0.1:9/v1".to_owned();
        let mut p = Script::new(&[Some(GOOD)]);
        assert!(
            login(&mut p, &store, &cat, &nowhere, Some("openai"))
                .await
                .unwrap()
                .is_none()
        );
        assert!(p.text().contains("could not be checked"), "{}", p.text());
        assert!(!store.credentials_path().exists());

        // Cancelled at either question: nothing happens.
        for answers in [&[None][..], &[Some("")], &[Some("1"), None], &[Some("9")]] {
            let mut p = Script::new(answers);
            assert!(
                login(&mut p, &store, &cat, &base_url, None)
                    .await
                    .unwrap()
                    .is_none()
            );
        }
        assert!(!store.credentials_path().exists());

        // A key pasted where the provider is asked for is refused without being repeated.
        for (given, answers) in [
            (Some("sk-pasted-too-early"), &[][..]),
            (None, &[Some("sk-pasted-too-early")]),
        ] {
            let mut p = Script::new(answers);
            assert!(
                login(&mut p, &store, &cat, &base_url, given)
                    .await
                    .unwrap()
                    .is_none()
            );
            assert!(p.text().contains("not one of"), "{}", p.text());
            assert!(!p.text().contains("sk-pasted"), "{}", p.text());
        }
    }

    #[tokio::test]
    async fn the_anthropic_key_is_checked_with_its_own_header_and_pages() {
        let (url, seen) = provider(anthropic_like).await;
        let cat = HttpCatalog::new().unwrap();
        let key = Secret::new(GOOD);
        let all = cat
            .models(ProviderArg::Anthropic, &url, Some(&key))
            .await
            .unwrap();
        assert_eq!(all, ["m1", "m2", "m3"]);
        let seen = seen.lock().unwrap().clone();
        assert_eq!(seen.len(), 2);
        assert!(
            seen[0].line.starts_with("GET /v1/models?limit=1000 "),
            "{seen:?}"
        );
        assert!(seen[1].line.contains("after_id=m2"), "{seen:?}");
        assert!(!seen[0].head.to_ascii_lowercase().contains("authorization"));
        let e = cat
            .check_key(ProviderArg::Anthropic, &url, &Secret::new("nope"))
            .await
            .unwrap_err();
        assert!(matches!(e, CatalogError::Rejected(_)), "{e:?}");
    }

    #[tokio::test]
    async fn logout_removes_a_saved_key() {
        let (_d, store) = store();
        let mut p = Script::new(&[]);
        assert!(
            logout(&mut p, &store, &Issuer::openai(), None)
                .await
                .unwrap()
                .is_none()
        );
        assert!(p.text().contains("no key is saved"), "{}", p.text());

        store
            .set_key(ProviderArg::Anthropic, &Secret::new("a"))
            .unwrap();
        store
            .set_key(ProviderArg::Openrouter, &Secret::new("o"))
            .unwrap();
        store
            .update(|s| s.provider = Some("openrouter".into()))
            .unwrap();
        // Asked which; the list holds the saved ones only.
        let mut p = Script::new(&[Some("2")]);
        assert_eq!(
            logout(&mut p, &store, &Issuer::openai(), None)
                .await
                .unwrap(),
            Some(ProviderArg::Openrouter)
        );
        assert!(!p.text().contains("opencode"), "{}", p.text());
        let saved = store.saved().unwrap();
        assert!(saved.key(ProviderArg::Openrouter).is_none());
        assert!(saved.key(ProviderArg::Anthropic).is_some());
        // It was the default: not any more.
        assert_eq!(saved.provider, None);
        // By name; one without a saved key is refused.
        let mut p = Script::new(&[]);
        assert!(
            logout(&mut p, &store, &Issuer::openai(), Some("openai"))
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(
            logout(&mut p, &store, &Issuer::openai(), Some("anthropic"))
                .await
                .unwrap(),
            Some(ProviderArg::Anthropic)
        );
        assert!(store.saved_key_providers().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_start_without_a_model_asks_for_one_and_saves_it() {
        let (url, seen) = provider(openai_like).await;
        let cat = HttpCatalog::new().unwrap();
        let (_d, store) = store();
        let base = format!("{url}/v1");
        let r = ResolvedProvider {
            provider: ProviderArg::Openai,
            wire: ProviderArg::Openai.wire(),
            base_url: base,
            model: String::new(),
            key_env: "OPENAI_API_KEY".into(),
            key: Some(Secret::new(GOOD)),
            chatgpt_file: None,
            inferred: false,
            provider_saved: false,
            key_saved: false,
        };
        // No filter, then a number: picked, and saved for the next start.
        let mut p = Script::new(&[Some(""), Some("3")]);
        let m = choose_start_model(&mut p, &cat, &store, &r).await.unwrap();
        assert_eq!(m.as_deref(), Some("zeta-1"));
        assert!(p.text().contains("no default model"), "{}", p.text());
        let saved = store.saved().unwrap();
        assert_eq!(saved.model(ProviderArg::Openai), Some("zeta-1"));
        // A filter that matches nothing, a second one that does; then it is picked.
        let mut p = Script::new(&[Some("nothing-like-this"), Some("zeta"), Some("1")]);
        let m = choose_start_model(&mut p, &cat, &store, &r).await.unwrap();
        assert_eq!(m.as_deref(), Some("zeta-1"));
        // An empty answer stops, and saves nothing new.
        let (_d2, store2) = self::store();
        let mut p = Script::new(&[Some(""), None]);
        let m = choose_start_model(&mut p, &cat, &store2, &r).await.unwrap();
        assert_eq!(m, None);
        assert_eq!(store2.saved().unwrap().model(ProviderArg::Openai), None);
        // Ctrl-C or Ctrl-D at the first question stops before the list is asked for.
        let asked = seen.lock().unwrap().len();
        let mut p = Script::new(&[None]);
        let m = choose_start_model(&mut p, &cat, &store2, &r).await.unwrap();
        assert_eq!(m, None);
        assert_eq!(seen.lock().unwrap().len(), asked);
        assert_eq!(store2.saved().unwrap().model(ProviderArg::Openai), None);
    }

    #[tokio::test]
    async fn model_is_picked_from_the_providers_list() {
        let (url, _) = provider(openai_like).await;
        let cat = HttpCatalog::new().unwrap();
        let key = Secret::new(GOOD);
        let base = format!("{url}/v1");
        let pick = |answers: &[Option<&'static str>], filter: Option<&'static str>| {
            let (cat, base, key) = (cat.clone(), base.clone(), key.clone());
            let answers = answers.to_vec();
            async move {
                let mut p = Script::new(&answers);
                let m = pick_model(
                    &mut p,
                    &cat,
                    ProviderArg::Openai,
                    &base,
                    Some(&key),
                    "alpha-2",
                    filter,
                )
                .await;
                (m, p.text())
            }
        };
        // Sorted, numbered, the current one marked; a number picks.
        let (m, text) = pick(&[Some("3")], None).await;
        assert_eq!(m.as_deref(), Some("zeta-1"));
        assert!(
            text.contains(" 1  alpha-1") && text.contains(" 2  alpha-2  (current)"),
            "{text}"
        );
        // An id from the list picks; one that is not in it does not.
        assert_eq!(
            pick(&[Some("alpha-1")], None).await.0.as_deref(),
            Some("alpha-1")
        );
        let (m, text) = pick(&[Some("gpt-9")], None).await;
        assert_eq!(m, None);
        assert!(text.contains("not in the list"), "{text}");
        // A filter narrows the list; numbers count in the narrowed list.
        let (m, text) = pick(&[Some("1")], Some("zeta")).await;
        assert_eq!(m.as_deref(), Some("zeta-1"));
        assert!(!text.contains("alpha"), "{text}");
        // An exact id is taken without a question.
        assert_eq!(
            pick(&[], Some("alpha-2")).await.0.as_deref(),
            Some("alpha-2")
        );
        // Empty: cancelled.
        assert_eq!(pick(&[Some("")], None).await.0, None);
        // A list that cannot be read is said, and nothing is picked.
        let mut p = Script::new(&[]);
        let m = pick_model(
            &mut p,
            &cat,
            ProviderArg::Openai,
            &base,
            Some(&Secret::new("wrong")),
            "x",
            None,
        )
        .await;
        assert_eq!(m, None);
        assert!(p.text().contains("could not be read"), "{}", p.text());
    }

    #[test]
    fn commands_and_their_argument() {
        assert_eq!(command_arg("/login", "/login"), Some(None));
        assert_eq!(
            command_arg("/login  openrouter ", "/login"),
            Some(Some("openrouter"))
        );
        assert_eq!(command_arg("/loginx", "/login"), None);
        assert_eq!(command_arg("/model", "/login"), None);
    }

    /// OpenCode Go's two answers, as `GET /inference/go/v1/models` and `/v1/usage` give them.
    /// `models.json` is recorded from the live list (a subset); `usage.json` is written from
    /// the documented shape (no key was available to read the real one).
    const GO_MODELS: &str = include_str!("../tests/fixtures/opencode-go/models.json");
    const GO_USAGE: &str = include_str!("../tests/fixtures/opencode-go/usage.json");

    fn go_like(path: &str, head: &str) -> (u16, String) {
        match path {
            "/inference/go/v1/models" => (200, GO_MODELS.into()),
            "/inference/go/v1/usage" if head.contains(&format!("authorization: bearer {GOOD}")) => {
                (200, GO_USAGE.into())
            }
            "/inference/go/v1/usage" => (401, r#"{"error":"no key"}"#.into()),
            _ => (404, "{}".into()),
        }
    }

    fn go_down(_: &str, _: &str) -> (u16, String) {
        (500, "boom".into())
    }

    fn go_no_subscription(_: &str, _: &str) -> (u16, String) {
        (
            403,
            r#"{"type":"error","error":{"type":"EntitlementError","message":"x"}}"#.into(),
        )
    }

    #[tokio::test]
    async fn go_models_and_usage_come_from_the_go_endpoints_and_models_are_cached() {
        let (url, seen) = provider(go_like).await;
        let base = format!("{url}/inference/go/openai/v1");
        let cat = HttpCatalog::new().unwrap();
        let key = Secret::new(GOOD);

        let ids = cat
            .models(ProviderArg::OpencodeGo, &base, Some(&key))
            .await
            .unwrap();
        // Chat models with a price; no embedding, decision or free contributor model.
        for id in ["kimi-k3.1-pro", "deepseek-v4.1-flash", "grok-4.7"] {
            assert!(ids.iter().any(|i| i == id), "{id} in {ids:?}");
        }
        for id in [
            "text-embedding-3-small",
            "gemini-decision-1",
            "iceman-contributor-free",
        ] {
            assert!(!ids.iter().any(|i| i == id), "{id} in {ids:?}");
        }
        {
            let first = seen.lock().unwrap();
            assert_eq!(first.len(), 1, "{first:?}");
            assert_eq!(first[0].line, "GET /inference/go/v1/models HTTP/1.1");
            assert!(
                first[0]
                    .head
                    .to_ascii_lowercase()
                    .contains(&format!("authorization: bearer {GOOD}")),
                "{:?}",
                first[0]
            );
        }
        // Kept for the process: another call, and the notes, make no request.
        cat.models(ProviderArg::OpencodeGo, &base, Some(&key))
            .await
            .unwrap();
        let notes = cat
            .model_notes(ProviderArg::OpencodeGo, &base, Some(&key))
            .await;
        assert!(notes["kimi-k3.1-pro"].contains('$'), "{notes:?}");
        assert_eq!(seen.lock().unwrap().len(), 1);

        let u = cat
            .usage(ProviderArg::OpencodeGo, &base, Some(&key))
            .await
            .unwrap();
        assert_eq!(u.rolling.as_ref().unwrap().percent, Some(37.5));
        assert_eq!(u.weekly.as_ref().unwrap().percent, Some(12.0));
        assert_eq!(
            u.monthly.as_ref().unwrap().resets_at.as_deref(),
            Some("2100-01-01T00:00:00Z")
        );
        let report = usage_report("/usage", &cat, ProviderArg::OpencodeGo, &base, Some(&key))
            .await
            .unwrap();
        assert!(
            report.contains("37.5% used") && report.contains("2099-12-17T05:00:00Z"),
            "{report}"
        );
        // The key is the caller's own: a wrong one is refused, not shown.
        let bad = Secret::new("sk-other");
        let e = usage_report("usage", &cat, ProviderArg::OpencodeGo, &base, Some(&bad))
            .await
            .unwrap_err();
        assert!(e.starts_with("usage:") && !e.contains("sk-other"), "{e}");
    }

    #[tokio::test]
    async fn usage_is_for_opencode_go_only() {
        let cat = HttpCatalog::new().unwrap();
        for provider in [ProviderArg::Anthropic, ProviderArg::Openrouter] {
            let e = usage_report("/usage", &cat, provider, "http://127.0.0.1:9/v1", None)
                .await
                .unwrap_err();
            assert_eq!(e, format!("/usage: not available for {}", provider.name()));
        }
    }

    #[tokio::test]
    async fn a_go_list_that_cannot_be_read_falls_back_to_the_built_in_one_with_one_line() {
        let (url, _) = provider(go_down).await;
        let (_d, _store) = store();
        let cat = HttpCatalog::new().unwrap();
        let key = Secret::new(GOOD);
        let base = format!("{url}/inference/go/openai/v1");
        let mut p = Script::new(&[Some("kimi-k3.1-pro")]);
        let picked = pick_model(
            &mut p,
            &cat,
            ProviderArg::OpencodeGo,
            &base,
            Some(&key),
            "x",
            None,
        )
        .await;
        assert_eq!(picked.as_deref(), Some("kimi-k3.1-pro"));
        let text = p.text();
        assert_eq!(text.matches("could not be read").count(), 1, "{text}");
        assert!(text.contains("built-in list"), "{text}");
        // The built-in list is on offer, with its notes.
        assert!(
            text.contains("deepseek-v4.1-flash") && text.contains('$'),
            "{text}"
        );
    }

    #[tokio::test]
    async fn the_go_subscription_error_is_named_by_the_catalog_too() {
        let (url, _) = provider(go_no_subscription).await;
        let cat = HttpCatalog::new().unwrap();
        let key = Secret::new(GOOD);
        let e = cat
            .usage(
                ProviderArg::OpencodeGo,
                &format!("{url}/inference/go/openai/v1"),
                Some(&key),
            )
            .await
            .unwrap_err();
        assert!(e.to_string().contains("no OpenCode Go subscription"), "{e}");
    }

    #[tokio::test]
    async fn login_lists_the_provider_by_its_label() {
        let (url, _) = provider(go_like).await;
        let (_d, store) = store();
        let cat = HttpCatalog::new().unwrap();
        let base = format!("{url}/inference/go/openai/v1");
        let base_url = |_: ProviderArg| base.clone();
        let mut p = Script::new(&[None]);
        let _ = login(&mut p, &store, &cat, &base_url, None).await.unwrap();
        let text = p.text();
        assert!(text.contains("opencode-go  (OpenCode Go)"), "{text}");
        // A name that is its own label is not repeated.
        assert!(!text.contains("openrouter  (openrouter)"), "{text}");
    }

    fn plan_like(path: &str, head: &str) -> (u16, String) {
        if !head.contains("authorization: bearer at-plan") || !head.contains("originator: crab") {
            return (
                401,
                crate::llm::siwc::tests::fixture("error-401-invalid-token.json").to_string(),
            );
        }
        match path {
            "/v1/models" => {
                let mut list = crate::llm::siwc::tests::fixture("models-list.json");
                // An entry a picker does not show.
                list["models"]
                    .as_array_mut()
                    .unwrap()
                    .push(serde_json::json!({"slug": "hidden-model", "visibility": "hide"}));
                (200, list.to_string())
            }
            _ => (404, "{}".into()),
        }
    }

    #[tokio::test]
    async fn the_chatgpt_list_is_read_with_the_sign_in() {
        let (url, seen) = provider(plan_like).await;
        let cat = HttpCatalog::new().unwrap();
        let base = format!("{url}/v1");
        let ids = cat
            .models(ProviderArg::Chatgpt, &base, Some(&Secret::new("at-plan")))
            .await
            .unwrap();
        assert!(ids.contains(&"gpt-6-luna".to_owned()), "{ids:?}");
        assert!(!ids.contains(&"hidden-model".to_owned()));
        let expected = crate::llm::siwc::tests::fixture("models-list.json")["models"]
            .as_array()
            .unwrap()
            .len();
        assert_eq!(ids.len(), expected);
        assert_eq!(seen.lock().unwrap()[0].line, "GET /v1/models HTTP/1.1");

        // A start without a model reads the list with the sign-in's access token.
        let (_d, store) = store();
        std::fs::create_dir_all(store.dir()).unwrap();
        let file = crate::llm::siwc::tests::write_signed_in(
            store.dir(),
            &Issuer::openai(),
            "at-plan",
            "rt-plan",
            chrono::Utc::now().timestamp() + 3000,
        );
        let r = ResolvedProvider {
            provider: ProviderArg::Chatgpt,
            wire: crate::llm::provider::WireApi::OpenAiResponses,
            base_url: base.clone(),
            model: String::new(),
            key_env: "OPENAI_API_KEY".into(),
            key: None,
            chatgpt_file: Some(file),
            inferred: false,
            provider_saved: false,
            key_saved: false,
        };
        let mut p = Script::new(&[Some("luna"), Some("1")]);
        let picked = choose_start_model(&mut p, &cat, &store, &r).await.unwrap();
        assert!(
            picked.as_deref().unwrap_or_default().contains("luna"),
            "{}",
            p.text()
        );
        let shown = p.text();
        assert!(
            !shown.contains("at-plan") && !shown.contains("rt-plan"),
            "{shown}"
        );
    }

    /// The person at the browser: once the sign-in URL is said, the callback is answered
    /// with a code from `fake` (which then serves the token answer), or, without `fake`, as
    /// declined.
    struct AtTheBrowser {
        script: Script,
        fake: Option<crate::llm::siwc::tests::FakeIssuer>,
        served: Option<tokio::task::JoinHandle<Vec<crate::llm::siwc::tests::Seen>>>,
    }

    impl AtTheBrowser {
        fn new(answers: &[Option<&'static str>]) -> Self {
            Self {
                script: Script::new(answers),
                fake: None,
                served: None,
            }
        }
    }

    impl Prompter for AtTheBrowser {
        fn say(&mut self, text: &str) {
            use crate::llm::siwc::tests::{ISSUED, token_answer};
            self.script.say(text);
            let Some(line) = text
                .lines()
                .map(str::trim)
                .find(|l| l.contains("/api/accounts/authorize?"))
            else {
                return;
            };
            let q: HashMap<String, String> = reqwest::Url::parse(line)
                .unwrap()
                .query_pairs()
                .into_owned()
                .collect();
            let mut params = vec![("state", q["state"].clone())];
            match self.fake.take() {
                Some(fake) => {
                    let issuer = fake.issuer.clone();
                    let answer =
                        token_answer("token-response.json", &issuer, &q["nonce"], "at", "rt");
                    self.served = Some(fake.serve(vec![(200, answer)]));
                    params.push(("code", "code-fixture".into()));
                    params.push(("client_id", ISSUED.into()));
                }
                None => params.push(("error", "access_denied".into())),
            }
            let url = reqwest::Url::parse_with_params(&q["redirect_uri"], params).unwrap();
            tokio::spawn(async move {
                let b = reqwest::Client::builder().no_proxy().build().unwrap();
                let _ = b.get(url).send().await;
            });
        }
        fn ask(&mut self, prompt: &str) -> Option<String> {
            self.script.ask(prompt)
        }
        fn ask_secret(&mut self, prompt: &str) -> Option<String> {
            self.script.ask_secret(prompt)
        }
    }

    /// `crab login --no-browser`: `chatgpt` picked from the list does not open the browser
    /// either.
    #[tokio::test]
    async fn chatgpt_picked_from_the_list_keeps_no_browser() {
        let (_d, store) = store();
        let cat = HttpCatalog::new().unwrap();
        let base_url = |_: ProviderArg| String::new();
        let mut p = AtTheBrowser::new(&[Some("chatgpt")]);
        let done = login_with_browser(&mut p, &store, &cat, &base_url, None, false)
            .await
            .unwrap();
        assert!(done.is_none());
        let text = p.script.text();
        assert!(text.contains("/api/accounts/authorize?"), "{text}");
        assert!(text.contains("access_denied"), "{text}");
        assert!(!text.contains("opening it in your browser"), "{text}");
    }

    #[tokio::test]
    async fn login_chatgpt_says_which_account_signed_in() {
        use crate::llm::siwc::tests::{FakeIssuer, SIGNED_IN_EMAIL};
        let (_d, store) = store();
        let fake = FakeIssuer::bind().await;
        let issuer = fake.issuer.clone();
        let mut p = AtTheBrowser::new(&[]);
        p.fake = Some(fake);
        let done = login_chatgpt(&mut p, &store, &issuer, false)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(done.provider, ProviderArg::Chatgpt);
        let text = p.script.text();
        assert!(
            text.contains(&format!("signed in with ChatGPT as {SIGNED_IN_EMAIL};")),
            "{text}"
        );
        assert_eq!(p.served.take().unwrap().await.unwrap().len(), 1);
        assert!(store.chatgpt_path().exists());
    }

    #[tokio::test]
    async fn logout_chatgpt_revokes_and_deletes_the_sign_in() {
        use crate::llm::siwc::tests::{FakeIssuer, write_signed_in};
        let (_d, store) = store();
        std::fs::create_dir_all(store.dir()).unwrap();
        let fake = FakeIssuer::bind().await;
        let issuer = fake.issuer.clone();
        write_signed_in(store.dir(), &issuer, "at", "rt-plan", 0);
        store
            .update(|s| s.provider = Some("chatgpt".into()))
            .unwrap();
        let discovery = serde_json::json!({
            "revocation_endpoint": format!("{}/oauth/revoke", issuer.as_str()),
        })
        .to_string();
        let served = fake.serve(vec![(200, discovery), (200, String::new())]);
        // Offered with the saved keys, and chosen by name.
        let mut p = Script::new(&[]);
        assert_eq!(
            logout(&mut p, &store, &issuer, Some("chatgpt"))
                .await
                .unwrap(),
            Some(ProviderArg::Chatgpt)
        );
        assert!(p.text().contains("revoked and deleted"), "{}", p.text());
        assert!(!store.chatgpt_path().exists());
        assert_eq!(store.saved().unwrap().provider, None);
        let seen = served.await.unwrap();
        assert_eq!(seen[1].form["token"], "rt-plan");
    }
}
