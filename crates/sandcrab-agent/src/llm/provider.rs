//! Provider selection: which wire API, which base URL, which credential, which model.
//!
//! Two wire APIs are implemented, each behind [`LlmClient`]: the Anthropic Messages API
//! ([`super::anthropic`]) and OpenAI-compatible Chat Completions ([`super::openai_chat`]).
//! A named preset (`opencode`) is a wire API plus defaults. Nothing here is a fallback:
//! the provider is named, or inferred from the single key that is set, and the choice is
//! printed.
//!
//! Credentials go through [`TokenSource`], so a client never holds a bare string and a
//! later source that refreshes (an OAuth login) plugs in without touching the clients'
//! callers or the engine.

use std::sync::Arc;

use async_trait::async_trait;

use super::anthropic::{self, AnthropicClient, AnthropicConfig};
use super::openai_chat::{OpenAiChatClient, OpenAiChatConfig};
use super::{LlmClient, LlmError};

pub const PROVIDER_ENV: &str = "CRABAGENT_PROVIDER";
pub const BASE_URL_ENV: &str = "CRABAGENT_BASE_URL";
pub const API_KEY_ENV_ENV: &str = "CRABAGENT_API_KEY_ENV";
pub const MODEL_ENV: &str = "CRABAGENT_MODEL";
pub const ECHO_REASONING_ENV: &str = "CRABAGENT_ECHO_REASONING";
pub const CACHE_CONTROL_ENV: &str = "CRABAGENT_CACHE_CONTROL";

pub const ANTHROPIC_KEY_ENV: &str = "ANTHROPIC_API_KEY";
pub const OPENCODE_KEY_ENV: &str = "OPENCODE_API_KEY";
pub const OPENROUTER_KEY_ENV: &str = "OPENROUTER_API_KEY";
pub const OPENAI_KEY_ENV: &str = "OPENAI_API_KEY";

/// OpenCode Console, pay-as-you-go, OpenAI Chat Completions (`<base>/chat/completions`).
pub const OPENCODE_BASE_URL: &str = "https://opencode.ai/inference/openai/v1";
/// OpenCode Console routes a conversation (and its prompt cache) by this header.
pub const OPENCODE_SESSION_HEADER: &str = "x-opencode-session";

/// OpenRouter, OpenAI Chat Completions.
pub const OPENROUTER_BASE_URL: &str = "https://openrouter.ai/api/v1";

const REDACTED: &str = "<redacted>";

/// A credential. `Debug` never prints it; [`Secret::expose`] is the only way to the value.
#[derive(Clone, PartialEq, Eq)]
pub struct Secret(String);

impl Secret {
    #[must_use]
    pub fn new(v: impl Into<String>) -> Self {
        Self(v.into())
    }

    #[must_use]
    pub fn expose(&self) -> &str {
        &self.0
    }

    /// `text` with every occurrence of the secret replaced (server messages may echo it).
    #[must_use]
    pub fn redact(&self, text: &str) -> String {
        if self.0.trim().is_empty() {
            text.to_owned()
        } else {
            text.replace(&self.0, REDACTED)
        }
    }
}

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(REDACTED)
    }
}

/// Where a client gets the bearer credential of a request.
///
/// Asked once per attempt, so a source may refresh between attempts. Implementations must
/// keep the value out of `Debug`.
#[async_trait]
pub trait TokenSource: Send + Sync + std::fmt::Debug {
    async fn token(&self) -> Result<Secret, LlmError>;

    /// Where the credential comes from, for messages (`$OPENCODE_API_KEY`). Never the value.
    fn origin(&self) -> String;
}

/// A fixed API key.
#[derive(Debug, Clone)]
pub struct StaticKey {
    key: Secret,
    origin: String,
}

impl StaticKey {
    #[must_use]
    pub fn new(key: Secret, origin: impl Into<String>) -> Self {
        Self {
            key,
            origin: origin.into(),
        }
    }
}

#[async_trait]
impl TokenSource for StaticKey {
    async fn token(&self) -> Result<Secret, LlmError> {
        Ok(self.key.clone())
    }

    fn origin(&self) -> String {
        self.origin.clone()
    }
}

/// The wire API a client speaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WireApi {
    AnthropicMessages,
    OpenAiChat,
}

/// A `--provider` value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderArg {
    /// The Anthropic API (`x-api-key`).
    Anthropic,
    /// Any OpenAI-compatible Chat Completions server; needs a base URL and a model.
    OpenAiCompatible,
    /// OpenCode Console: OpenAI-compatible, with its base URL, key variable and model.
    Opencode,
    /// OpenRouter: OpenAI-compatible, with its base URL and key variable; needs a model.
    Openrouter,
}

/// The hosted providers a lone key can select, with the variable that selects each.
const HOSTED: [(ProviderArg, &str); 3] = [
    (ProviderArg::Anthropic, ANTHROPIC_KEY_ENV),
    (ProviderArg::Opencode, OPENCODE_KEY_ENV),
    (ProviderArg::Openrouter, OPENROUTER_KEY_ENV),
];

const PROVIDER_NAMES: &str = "anthropic|openai-compatible|opencode|openrouter";

impl ProviderArg {
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Anthropic => "anthropic",
            Self::OpenAiCompatible => "openai-compatible",
            Self::Opencode => "opencode",
            Self::Openrouter => "openrouter",
        }
    }

    #[must_use]
    pub fn wire(self) -> WireApi {
        match self {
            Self::Anthropic => WireApi::AnthropicMessages,
            Self::OpenAiCompatible | Self::Opencode | Self::Openrouter => WireApi::OpenAiChat,
        }
    }

    /// The variable the key is read from unless `--api-key-env` names another.
    #[must_use]
    pub fn default_key_env(self) -> &'static str {
        match self {
            Self::Anthropic => ANTHROPIC_KEY_ENV,
            Self::OpenAiCompatible => OPENAI_KEY_ENV,
            Self::Opencode => OPENCODE_KEY_ENV,
            Self::Openrouter => OPENROUTER_KEY_ENV,
        }
    }

    #[must_use]
    pub fn default_base_url(self) -> Option<&'static str> {
        match self {
            Self::Anthropic => Some(anthropic::DEFAULT_BASE_URL),
            Self::OpenAiCompatible => None,
            Self::Opencode => Some(OPENCODE_BASE_URL),
            Self::Openrouter => Some(OPENROUTER_BASE_URL),
        }
    }

    #[must_use]
    pub fn default_model(self) -> Option<&'static str> {
        match self {
            Self::Anthropic => Some(anthropic::DEFAULT_MODEL),
            Self::OpenAiCompatible | Self::Opencode | Self::Openrouter => None,
        }
    }

    /// A local server may need no key; the hosted providers always do.
    #[must_use]
    pub fn key_required(self) -> bool {
        !matches!(self, Self::OpenAiCompatible)
    }
}

pub fn parse_provider(s: &str) -> Result<ProviderArg, String> {
    match s.trim().to_ascii_lowercase().as_str() {
        "anthropic" => Ok(ProviderArg::Anthropic),
        "openai-compatible" | "openai_compatible" | "openai" => Ok(ProviderArg::OpenAiCompatible),
        "opencode" => Ok(ProviderArg::Opencode),
        "openrouter" => Ok(ProviderArg::Openrouter),
        other => Err(format!("unknown provider `{other}` ({PROVIDER_NAMES})")),
    }
}

/// What the command line asked for (flags only; the environment is read by [`resolve`]).
#[derive(Debug, Clone, Copy, Default)]
pub struct ProviderRequest<'a> {
    pub provider: Option<ProviderArg>,
    pub base_url: Option<&'a str>,
    pub model: Option<&'a str>,
    pub api_key_env: Option<&'a str>,
}

/// A provider with every choice made.
#[derive(Debug, Clone)]
pub struct ResolvedProvider {
    pub provider: ProviderArg,
    pub base_url: String,
    pub model: String,
    /// The variable the key was read from.
    pub key_env: String,
    /// `None` only for `openai-compatible` without a key (a local server).
    pub key: Option<Secret>,
    /// The provider was not named: it follows from the one key that is set.
    pub inferred: bool,
}

impl ResolvedProvider {
    /// One line for the start of a session. Never contains the key.
    #[must_use]
    pub fn notice(&self) -> String {
        let key = if self.key.is_some() {
            format!("key from ${}", self.key_env)
        } else {
            "no key".to_owned()
        };
        let why = if self.inferred {
            format!(" (chosen because only ${} is set)", self.key_env)
        } else {
            String::new()
        };
        format!(
            "provider {}{why}: {}, model {}, {key}",
            self.provider.name(),
            self.base_url,
            self.model
        )
    }
}

/// Why [`resolve`] could not settle a provider. The two sign-in cases are their own
/// variants: a front end without a terminal (`crabagent acp`) answers them with
/// "authentication required" and names the variable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolveError {
    /// No provider is named and none of the hosted providers' keys is set.
    NoKey,
    /// The provider is settled and the variable its key is read from is unset.
    MissingKey {
        provider: ProviderArg,
        key_env: String,
    },
    /// Everything else: an unknown provider, two keys and no choice, no base URL, no model.
    Invalid(String),
}

impl std::fmt::Display for ResolveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoKey => write!(
                f,
                "no API key: set {ANTHROPIC_KEY_ENV}, {OPENCODE_KEY_ENV} or \
                 {OPENROUTER_KEY_ENV} (environment or .env), or name a provider with \
                 --provider"
            ),
            Self::MissingKey { provider, key_env } => write!(
                f,
                "{key_env} is not set (the key for provider {}): export it or put it in a \
                 .env file",
                provider.name()
            ),
            Self::Invalid(m) => f.write_str(m),
        }
    }
}

impl std::error::Error for ResolveError {}

impl From<String> for ResolveError {
    fn from(m: String) -> Self {
        Self::Invalid(m)
    }
}

/// Settle provider, base URL, key and model. `lookup` reads a variable (process
/// environment, then `.env`); empty values count as unset.
///
/// Precedence, each on its own: a flag, then its `CRABAGENT_*` variable, then the
/// provider's default. Without a named provider: the one of `ANTHROPIC_API_KEY` /
/// `OPENCODE_API_KEY` / `OPENROUTER_API_KEY` that is set; more than one set is an error,
/// never a silent pick.
pub fn resolve(
    req: &ProviderRequest<'_>,
    lookup: &dyn Fn(&str) -> Option<String>,
) -> Result<ResolvedProvider, ResolveError> {
    let get = |k: &str| lookup(k).filter(|v| !v.trim().is_empty());
    let flag = |v: Option<&str>| {
        v.map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_owned)
    };

    let base_url_given = flag(req.base_url).or_else(|| get(BASE_URL_ENV));
    let named = match req.provider {
        Some(p) => Some(p),
        None => match get(PROVIDER_ENV) {
            Some(v) => Some(parse_provider(&v).map_err(|e| format!("{PROVIDER_ENV}: {e}"))?),
            None => None,
        },
    };
    let (provider, inferred) = match named {
        Some(p) => (p, false),
        None if base_url_given.is_some() => {
            return Err(format!(
                "a base URL is set (--base-url / {BASE_URL_ENV}) but no provider: name the API \
                 it speaks with --provider {PROVIDER_NAMES} (or {PROVIDER_ENV})"
            )
            .into());
        }
        None => {
            let set: Vec<(ProviderArg, &str)> = HOSTED
                .into_iter()
                .filter(|(_, var)| get(var).is_some())
                .collect();
            match set.as_slice() {
                // Unchanged from before provider selection existed: not announced.
                [(ProviderArg::Anthropic, _)] => (ProviderArg::Anthropic, false),
                [(p, _)] => (*p, true),
                [] => return Err(ResolveError::NoKey),
                many => {
                    let vars: Vec<&str> = many.iter().map(|(_, v)| *v).collect();
                    let names: Vec<&str> = many.iter().map(|(p, _)| p.name()).collect();
                    return Err(format!(
                        "more than one API key is set ({}): choose with --provider {} (or \
                         {PROVIDER_ENV})",
                        vars.join(", "),
                        names.join("|")
                    )
                    .into());
                }
            }
        }
    };

    let key_env_named = flag(req.api_key_env).or_else(|| get(API_KEY_ENV_ENV));
    let key_env = key_env_named
        .clone()
        .unwrap_or_else(|| provider.default_key_env().to_owned());
    let key = get(&key_env).map(Secret::new);
    if key.is_none() && (provider.key_required() || key_env_named.is_some()) {
        return Err(ResolveError::MissingKey { provider, key_env });
    }

    let base_url = base_url_given
        .or_else(|| {
            // Kept from before provider selection existed.
            (provider == ProviderArg::Anthropic)
                .then(|| get("ANTHROPIC_BASE_URL"))
                .flatten()
        })
        .or_else(|| provider.default_base_url().map(str::to_owned))
        .ok_or_else(|| {
            format!(
                "provider {} needs a base URL: --base-url (or {BASE_URL_ENV}), e.g. \
                 http://127.0.0.1:11434/v1",
                provider.name()
            )
        })?;
    if !(base_url.starts_with("http://") || base_url.starts_with("https://")) {
        return Err(format!("base URL `{base_url}` must start with http:// or https://").into());
    }

    let model = flag(req.model)
        .or_else(|| get(MODEL_ENV))
        .or_else(|| provider.default_model().map(str::to_owned))
        .ok_or_else(|| {
            format!(
                "provider {} has no default model: --model (or {MODEL_ENV})",
                provider.name()
            )
        })?;

    Ok(ResolvedProvider {
        provider,
        base_url,
        model,
        key_env,
        key,
        inferred,
    })
}

/// Request options that are not part of the provider choice.
#[derive(Debug, Clone, Default)]
pub struct ClientOptions {
    /// `None`: the Anthropic client's default; not sent at all on the OpenAI-compatible path.
    pub max_tokens: Option<u32>,
    pub effort: Option<String>,
    /// Anthropic only: the server-side refusal fallback.
    pub fallback: bool,
    /// OpenAI-compatible only: send stored reasoning back with assistant messages. `None`:
    /// the provider's default ([`echo_reasoning_default`]).
    pub echo_reasoning: Option<bool>,
    /// OpenAI-compatible only: send `cache_control` breakpoints. `None`: the provider's
    /// default ([`cache_control_default`]).
    pub cache_control: Option<bool>,
}

/// OpenRouter documents that reasoning must be passed back unchanged for tool-calling
/// continuity; other servers differ, so they get it only on request.
#[must_use]
pub fn echo_reasoning_default(provider: ProviderArg) -> bool {
    provider == ProviderArg::Openrouter
}

/// Explicit cache breakpoints are accepted by OpenRouter for Anthropic models (seen live);
/// elsewhere they are sent only on request.
#[must_use]
pub fn cache_control_default(provider: ProviderArg, model: &str) -> bool {
    provider == ProviderArg::Openrouter && model.starts_with("anthropic/")
}

/// The client for a resolved provider. The engine only ever sees the [`LlmClient`].
pub fn build_client(
    p: &ResolvedProvider,
    opts: &ClientOptions,
) -> Result<Arc<dyn LlmClient>, LlmError> {
    match p.provider.wire() {
        WireApi::AnthropicMessages => {
            let key = p.key.as_ref().map_or("", Secret::expose);
            let mut cfg = AnthropicConfig::new(key, &p.model);
            if let Some(n) = opts.max_tokens {
                cfg.max_tokens = n;
            }
            cfg.effort.clone_from(&opts.effort);
            cfg.fallback = opts.fallback;
            cfg.base_url.clone_from(&p.base_url);
            Ok(Arc::new(AnthropicClient::new(cfg)?))
        }
        WireApi::OpenAiChat => Ok(Arc::new(OpenAiChatClient::new(openai_chat_config(
            p, opts,
        ))?)),
    }
}

/// The Chat Completions client configuration of a resolved provider: the preset's defaults,
/// then what the options say.
#[must_use]
pub fn openai_chat_config(p: &ResolvedProvider, opts: &ClientOptions) -> OpenAiChatConfig {
    let mut cfg = OpenAiChatConfig::new(&p.base_url, &p.model);
    cfg.provider = p.provider.name().to_owned();
    cfg.token = p
        .key
        .clone()
        .map(|k| Arc::new(StaticKey::new(k, format!("${}", p.key_env))) as Arc<dyn TokenSource>);
    cfg.max_tokens = opts.max_tokens;
    cfg.effort.clone_from(&opts.effort);
    cfg.echo_reasoning = opts
        .echo_reasoning
        .unwrap_or_else(|| echo_reasoning_default(p.provider));
    cfg.cache_control = opts
        .cache_control
        .unwrap_or_else(|| cache_control_default(p.provider, &p.model));
    // The session id header is OpenCode's own: no other provider is sent it.
    if p.provider == ProviderArg::Opencode {
        cfg.extra_headers.push((
            OPENCODE_SESSION_HEADER.to_owned(),
            format!("ses_{}", uuid::Uuid::new_v4().simple()),
        ));
    }
    cfg
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &str = "oc_sk_very-secret-value";

    fn env<'a>(vars: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |k| {
            vars.iter()
                .find(|(n, _)| *n == k)
                .map(|(_, v)| (*v).to_owned())
        }
    }

    fn req(provider: Option<ProviderArg>) -> ProviderRequest<'static> {
        ProviderRequest {
            provider,
            ..ProviderRequest::default()
        }
    }

    #[test]
    fn one_key_decides_and_two_keys_need_a_choice() {
        let p = resolve(&req(None), &env(&[(ANTHROPIC_KEY_ENV, "sk-ant-x")])).unwrap();
        assert_eq!(p.provider, ProviderArg::Anthropic);
        assert!(!p.inferred);
        assert_eq!(p.base_url, anthropic::DEFAULT_BASE_URL);
        assert_eq!(p.model, anthropic::DEFAULT_MODEL);

        // Only anthropic has a default model.
        let e = resolve(&req(None), &env(&[(OPENCODE_KEY_ENV, KEY)]))
            .unwrap_err()
            .to_string();
        assert!(e.contains("provider opencode has no default model"), "{e}");
        let with_model = ProviderRequest {
            model: Some("kimi-k3"),
            ..ProviderRequest::default()
        };
        let p = resolve(&with_model, &env(&[(OPENCODE_KEY_ENV, KEY)])).unwrap();
        assert_eq!(p.provider, ProviderArg::Opencode);
        assert!(p.inferred);
        assert_eq!(p.base_url, OPENCODE_BASE_URL);
        assert_eq!(p.model, "kimi-k3");
        let n = p.notice();
        assert!(
            n.contains("provider opencode")
                && n.contains("only $OPENCODE_API_KEY is set")
                && n.contains(OPENCODE_BASE_URL),
            "{n}"
        );

        let both = [(ANTHROPIC_KEY_ENV, "sk-ant-x"), (OPENCODE_KEY_ENV, KEY)];
        let e = resolve(&req(None), &env(&both)).unwrap_err().to_string();
        assert!(
            e.contains("more than one API key") && e.contains("--provider anthropic|opencode"),
            "{e}"
        );
        let opencode = ProviderRequest {
            provider: Some(ProviderArg::Opencode),
            ..with_model
        };
        let p = resolve(&opencode, &env(&both)).unwrap();
        assert_eq!(p.provider, ProviderArg::Opencode);
        assert!(!p.inferred);
        let with_env = [both[0], both[1], (PROVIDER_ENV, "anthropic")];
        let p = resolve(&req(None), &env(&with_env)).unwrap();
        assert_eq!(p.provider, ProviderArg::Anthropic);
        // The flag beats the variable.
        let p = resolve(&opencode, &env(&with_env)).unwrap();
        assert_eq!(p.provider, ProviderArg::Opencode);

        // OpenRouter: its key selects it, and it has no default model.
        let or = [(OPENROUTER_KEY_ENV, KEY)];
        let e = resolve(&req(None), &env(&or)).unwrap_err().to_string();
        assert!(e.contains("no default model"), "{e}");
        let r = ProviderRequest {
            model: Some("vendor/model"),
            ..ProviderRequest::default()
        };
        let p = resolve(&r, &env(&or)).unwrap();
        assert_eq!(p.provider, ProviderArg::Openrouter);
        assert_eq!(p.base_url, OPENROUTER_BASE_URL);
        assert!(p.inferred);

        let e = resolve(&req(None), &env(&[])).unwrap_err().to_string();
        assert!(e.contains("no API key"), "{e}");
        let e = resolve(&req(None), &env(&[(PROVIDER_ENV, "bedrock")]))
            .unwrap_err()
            .to_string();
        assert!(e.contains("unknown provider `bedrock`"), "{e}");
    }

    #[test]
    fn flags_beat_variables_beat_defaults() {
        let vars = [
            (OPENCODE_KEY_ENV, KEY),
            (BASE_URL_ENV, "https://env.example/v1"),
            (MODEL_ENV, "env-model"),
            ("MY_KEY", "other-secret"),
        ];
        let p = resolve(&req(Some(ProviderArg::Opencode)), &env(&vars)).unwrap();
        assert_eq!(p.base_url, "https://env.example/v1");
        assert_eq!(p.model, "env-model");
        assert_eq!(p.key_env, OPENCODE_KEY_ENV);

        let r = ProviderRequest {
            provider: Some(ProviderArg::Opencode),
            base_url: Some("https://flag.example/v1"),
            model: Some("flag-model"),
            api_key_env: Some("MY_KEY"),
        };
        let p = resolve(&r, &env(&vars)).unwrap();
        assert_eq!(p.base_url, "https://flag.example/v1");
        assert_eq!(p.model, "flag-model");
        assert_eq!(p.key_env, "MY_KEY");
        assert_eq!(p.key.as_ref().unwrap().expose(), "other-secret");

        // A named key variable that is unset is an error, also where a key is optional.
        let r = ProviderRequest {
            provider: Some(ProviderArg::OpenAiCompatible),
            base_url: Some("http://127.0.0.1:1/v1"),
            model: Some("m"),
            api_key_env: Some("NOPE"),
        };
        let e = resolve(&r, &env(&vars)).unwrap_err().to_string();
        assert!(e.contains("NOPE is not set"), "{e}");
    }

    #[test]
    fn openai_compatible_needs_url_and_model_but_not_a_key() {
        let none = env(&[]);
        let r = req(Some(ProviderArg::OpenAiCompatible));
        let e = resolve(&r, &none).unwrap_err().to_string();
        assert!(e.contains("needs a base URL"), "{e}");
        let r = ProviderRequest {
            base_url: Some("http://127.0.0.1:11434/v1"),
            ..r
        };
        let e = resolve(&r, &none).unwrap_err().to_string();
        assert!(e.contains("no default model"), "{e}");
        let r = ProviderRequest {
            model: Some("qwen"),
            ..r
        };
        let p = resolve(&r, &none).unwrap();
        assert!(p.key.is_none());
        assert!(p.notice().contains("no key"));
        build_client(&p, &ClientOptions::default()).unwrap();

        // A base URL alone does not say which API it speaks.
        let r = ProviderRequest {
            base_url: Some("http://127.0.0.1:11434/v1"),
            ..ProviderRequest::default()
        };
        let e = resolve(&r, &env(&[(ANTHROPIC_KEY_ENV, "k")]))
            .unwrap_err()
            .to_string();
        assert!(e.contains("no provider"), "{e}");
        let r = ProviderRequest {
            provider: Some(ProviderArg::OpenAiCompatible),
            base_url: Some("localhost:11434"),
            model: Some("m"),
            api_key_env: None,
        };
        assert!(
            resolve(&r, &none)
                .unwrap_err()
                .to_string()
                .contains("http://")
        );
        // Hosted providers always need their key.
        let e = resolve(&req(Some(ProviderArg::Opencode)), &none)
            .unwrap_err()
            .to_string();
        assert!(e.contains("OPENCODE_API_KEY is not set"), "{e}");
    }

    #[test]
    fn anthropic_keeps_its_base_url_variable() {
        let vars = [
            (ANTHROPIC_KEY_ENV, "sk-ant-x"),
            ("ANTHROPIC_BASE_URL", "http://127.0.0.1:9"),
        ];
        let p = resolve(&req(None), &env(&vars)).unwrap();
        assert_eq!(p.base_url, "http://127.0.0.1:9");
        let c = build_client(&p, &ClientOptions::default()).unwrap();
        assert_eq!(c.model(), anthropic::DEFAULT_MODEL);
    }

    #[tokio::test]
    async fn the_key_is_in_no_debug_output() {
        let r = ProviderRequest {
            model: Some("m"),
            ..ProviderRequest::default()
        };
        let p = resolve(&r, &env(&[(OPENCODE_KEY_ENV, KEY)])).unwrap();
        let shown = format!("{p:?} {:?} {}", p.key, p.notice());
        assert!(!shown.contains(KEY), "{shown}");
        assert!(shown.contains(REDACTED));

        let src = StaticKey::new(Secret::new(KEY), "$OPENCODE_API_KEY");
        let shown = format!("{src:?} {}", src.origin());
        assert!(!shown.contains(KEY), "{shown}");
        assert_eq!(src.token().await.unwrap().expose(), KEY);
        assert_eq!(
            Secret::new(KEY).redact(&format!("bad key {KEY}!")),
            "bad key <redacted>!"
        );
    }

    #[test]
    fn preset_defaults_for_reasoning_and_cache_breakpoints() {
        use ProviderArg::{Anthropic, OpenAiCompatible, Opencode, Openrouter};
        assert!(echo_reasoning_default(Openrouter));
        assert!(cache_control_default(
            Openrouter,
            "anthropic/claude-haiku-5.5"
        ));
        assert!(!cache_control_default(Openrouter, "openai/gpt-5.4-nano"));
        for p in [Anthropic, OpenAiCompatible, Opencode] {
            assert!(!echo_reasoning_default(p), "{p:?}");
            assert!(
                !cache_control_default(p, "anthropic/claude-haiku-5.5"),
                "{p:?}"
            );
        }
        // The session id header is OpenCode's own: no other preset sends it.
        let vars = [(OPENROUTER_KEY_ENV, KEY), (OPENCODE_KEY_ENV, KEY)];
        for (provider, id) in [(Openrouter, "openrouter"), (Opencode, "opencode")] {
            let r = ProviderRequest {
                provider: Some(provider),
                model: Some("anthropic/claude-haiku-5.5"),
                ..ProviderRequest::default()
            };
            let p = resolve(&r, &env(&vars)).unwrap();
            let c = build_client(&p, &ClientOptions::default()).unwrap();
            assert_eq!(c.provider().name, id);
            assert_eq!(c.provider().base_url, p.base_url);
            let cfg = openai_chat_config(&p, &ClientOptions::default());
            let sends_session = cfg
                .extra_headers
                .iter()
                .any(|(h, v)| h == OPENCODE_SESSION_HEADER && v.starts_with("ses_"));
            assert_eq!(sends_session, provider == Opencode);
            assert_eq!(cfg.extra_headers.len(), usize::from(provider == Opencode));
            assert_eq!(cfg.cache_control, provider == Openrouter);
            assert_eq!(cfg.echo_reasoning, provider == Openrouter);
            // The flags override either way.
            let flipped = ClientOptions {
                echo_reasoning: Some(provider != Openrouter),
                cache_control: Some(provider != Openrouter),
                ..ClientOptions::default()
            };
            let cfg = openai_chat_config(&p, &flipped);
            assert_eq!(cfg.cache_control, provider != Openrouter);
            assert_eq!(cfg.echo_reasoning, provider != Openrouter);
        }
    }

    #[test]
    fn provider_names_parse() {
        for p in [
            ProviderArg::Anthropic,
            ProviderArg::OpenAiCompatible,
            ProviderArg::Opencode,
            ProviderArg::Openrouter,
        ] {
            assert_eq!(parse_provider(p.name()).unwrap(), p);
        }
        assert_eq!(
            parse_provider("OpenAI").unwrap(),
            ProviderArg::OpenAiCompatible
        );
        assert!(parse_provider("rig").is_err());
    }
}
