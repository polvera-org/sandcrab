//! Provider selection: which wire API, which base URL, which credential, which model.
//!
//! Three wire APIs are implemented, each behind [`LlmClient`]: the Anthropic Messages API
//! ([`super::anthropic`]), OpenAI-compatible Chat Completions ([`super::openai_chat`]) and
//! the OpenAI Responses API ([`super::openai_responses`]). A named preset (`opencode`,
//! `openai`) is a wire API plus defaults. Nothing here is a fallback: the provider is
//! named, or inferred from the single key that is set, and the choice is printed.
//!
//! Credentials go through [`TokenSource`], so a client never holds a bare string, and a
//! source that refreshes ([`super::codex_auth::CodexAuth`]) plugs in without touching the
//! clients' callers or the engine.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;

use super::anthropic::{self, AnthropicClient, AnthropicConfig};
use super::codex_auth::{self, CodexAuth};
use super::openai_chat::{OpenAiChatClient, OpenAiChatConfig};
use super::openai_responses::request::Instructions;
use super::openai_responses::{OpenAiResponsesClient, OpenAiResponsesConfig};
use super::siwc::{Issuer, SiwcAuth};
use super::{LlmClient, LlmError};

pub const PROVIDER_ENV: &str = "SANDCRAB_AGENT_PROVIDER";
pub const BASE_URL_ENV: &str = "SANDCRAB_AGENT_BASE_URL";
pub const API_KEY_ENV_ENV: &str = "SANDCRAB_AGENT_API_KEY_ENV";
pub const MODEL_ENV: &str = "SANDCRAB_AGENT_MODEL";
pub const ECHO_REASONING_ENV: &str = "SANDCRAB_AGENT_ECHO_REASONING";
pub const CACHE_CONTROL_ENV: &str = "SANDCRAB_AGENT_CACHE_CONTROL";
pub const WIRE_API_ENV: &str = "SANDCRAB_AGENT_WIRE_API";
pub const REASONING_SUMMARY_ENV: &str = "SANDCRAB_AGENT_REASONING_SUMMARY";

pub const ANTHROPIC_KEY_ENV: &str = "ANTHROPIC_API_KEY";
pub const OPENCODE_KEY_ENV: &str = "OPENCODE_API_KEY";
pub const OPENROUTER_KEY_ENV: &str = "OPENROUTER_API_KEY";
pub const OPENAI_KEY_ENV: &str = "OPENAI_API_KEY";
pub const SUBQ_KEY_ENV: &str = "SUBQ_API_KEY";

/// OpenCode Console, pay-as-you-go, OpenAI Chat Completions (`<base>/chat/completions`).
pub const OPENCODE_BASE_URL: &str = "https://opencode.ai/inference/openai/v1";
/// OpenCode Console routes a conversation (and its prompt cache) by this header.
pub const OPENCODE_SESSION_HEADER: &str = "x-opencode-session";

/// OpenRouter, OpenAI Chat Completions.
pub const OPENROUTER_BASE_URL: &str = "https://openrouter.ai/api/v1";

/// SubQ, OpenAI Chat Completions.
pub const SUBQ_BASE_URL: &str = "https://api.subq.ai/v1";

/// The OpenAI API, Responses (`<base>/responses`).
pub const OPENAI_BASE_URL: &str = "https://api.openai.com/v1";
/// The ChatGPT-backed endpoint the Codex CLI calls with a ChatGPT sign-in (Responses).
pub const CODEX_BASE_URL: &str = "https://chatgpt.com/backend-api/codex";

/// The flag that allows `--provider codex`.
pub const CODEX_OPT_IN_FLAG: &str = "--allow-codex-token-reuse";
/// Why `--provider codex` needs [`CODEX_OPT_IN_FLAG`]: the finding of the terms research
/// (`docs/design/agent-providers.md`), in one paragraph.
pub const CODEX_TERMS_FINDING: &str = "OpenAI's published terms do not allow it: the route \
they offer to other clients is Sign in with ChatGPT with the client's own registration \
(tokens obtained \"only through OpenAI's supported sign-in flow\", no impersonating \
\"another application\", and \"do not point it at ChatGPT's backend-api endpoints\"), and \
the Terms of Use forbid circumventing restrictions. The account holder risks rate limits, \
suspension or loss of the ChatGPT account";

/// Why `crab serve` refuses provider `chatgpt`: serve gives other programs a Responses API,
/// and the Sign in with ChatGPT terms do not allow that with the person's plan.
pub const CHATGPT_SERVE_REFUSAL: &str = "provider chatgpt is not available in `crab serve`: \
the Sign in with ChatGPT terms (section 3.1) say \"do not provide general-purpose API access \
for other tools or unrelated requests\" and \"use the user's plan only for the application \
they connected\", and serve gives other programs an API. Use the ChatGPT plan in `crab` or \
`crab acp`, and another provider for serve";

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

    /// Request headers that belong to the credential handed out last and are not secret
    /// (an account id). Read after [`TokenSource::token`].
    fn headers(&self) -> Vec<(String, String)> {
        Vec::new()
    }

    /// The server answered 401 to `rejected`. `Ok(true)`: another credential is available
    /// now (it was refreshed), so the request is worth one more attempt. A fixed key has
    /// nothing to renew.
    async fn renew_rejected(&self, _rejected: &Secret) -> Result<bool, LlmError> {
        Ok(false)
    }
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
    OpenAiResponses,
}

impl WireApi {
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::AnthropicMessages => "messages",
            Self::OpenAiChat => "chat",
            Self::OpenAiResponses => "responses",
        }
    }
}

/// A `--wire-api` value: which API an `openai-compatible` server is spoken to in.
pub fn parse_wire_api(s: &str) -> Result<WireApi, String> {
    match s.trim().to_ascii_lowercase().as_str() {
        "chat" | "chat-completions" | "chat_completions" => Ok(WireApi::OpenAiChat),
        "responses" => Ok(WireApi::OpenAiResponses),
        other => Err(format!("unknown wire API `{other}` (chat|responses)")),
    }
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
    /// SubQ: OpenAI-compatible, with its base URL and key variable; needs a model.
    Subq,
    /// The OpenAI API over Responses, with a static API key; needs a model.
    Openai,
    /// The ChatGPT-backed Responses endpoint with the sign-in the Codex CLI stored. Only
    /// behind [`CODEX_OPT_IN_FLAG`].
    Codex,
    /// The OpenAI API over Responses on the person's ChatGPT plan, with crab's own Sign in
    /// with ChatGPT ([`super::siwc`]); needs a model.
    Chatgpt,
}

/// The hosted providers a lone key can select, with the variable that selects each.
const HOSTED: [(ProviderArg, &str); 4] = [
    (ProviderArg::Anthropic, ANTHROPIC_KEY_ENV),
    (ProviderArg::Opencode, OPENCODE_KEY_ENV),
    (ProviderArg::Openrouter, OPENROUTER_KEY_ENV),
    (ProviderArg::Subq, SUBQ_KEY_ENV),
];

const PROVIDER_NAMES: &str =
    "anthropic|openai-compatible|opencode|openrouter|subq|openai|chatgpt|codex";

impl ProviderArg {
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Anthropic => "anthropic",
            Self::OpenAiCompatible => "openai-compatible",
            Self::Opencode => "opencode",
            Self::Openrouter => "openrouter",
            Self::Subq => "subq",
            Self::Openai => "openai",
            Self::Codex => "codex",
            Self::Chatgpt => "chatgpt",
        }
    }

    /// The wire API the provider speaks (for `openai-compatible`: unless `--wire-api` says
    /// otherwise).
    #[must_use]
    pub fn wire(self) -> WireApi {
        match self {
            Self::Anthropic => WireApi::AnthropicMessages,
            Self::OpenAiCompatible | Self::Opencode | Self::Openrouter | Self::Subq => {
                WireApi::OpenAiChat
            }
            Self::Openai | Self::Codex | Self::Chatgpt => WireApi::OpenAiResponses,
        }
    }

    /// The variable the key is read from unless `--api-key-env` names another.
    #[must_use]
    pub fn default_key_env(self) -> &'static str {
        match self {
            Self::Anthropic => ANTHROPIC_KEY_ENV,
            // `codex` and `chatgpt` read no key at all (see `key_required`).
            Self::OpenAiCompatible | Self::Openai | Self::Codex | Self::Chatgpt => OPENAI_KEY_ENV,
            Self::Opencode => OPENCODE_KEY_ENV,
            Self::Openrouter => OPENROUTER_KEY_ENV,
            Self::Subq => SUBQ_KEY_ENV,
        }
    }

    #[must_use]
    pub fn default_base_url(self) -> Option<&'static str> {
        match self {
            Self::Anthropic => Some(anthropic::DEFAULT_BASE_URL),
            Self::OpenAiCompatible => None,
            Self::Opencode => Some(OPENCODE_BASE_URL),
            Self::Openrouter => Some(OPENROUTER_BASE_URL),
            Self::Subq => Some(SUBQ_BASE_URL),
            Self::Openai | Self::Chatgpt => Some(OPENAI_BASE_URL),
            Self::Codex => Some(CODEX_BASE_URL),
        }
    }

    #[must_use]
    pub fn default_model(self) -> Option<&'static str> {
        match self {
            Self::Anthropic => Some(anthropic::DEFAULT_MODEL),
            Self::OpenAiCompatible
            | Self::Opencode
            | Self::Openrouter
            | Self::Subq
            | Self::Openai
            | Self::Codex
            | Self::Chatgpt => None,
        }
    }

    /// A local server may need no key, `codex` and `chatgpt` use a stored sign-in; the
    /// other hosted providers always need theirs.
    #[must_use]
    pub fn key_required(self) -> bool {
        !matches!(self, Self::OpenAiCompatible | Self::Codex | Self::Chatgpt)
    }
}

pub fn parse_provider(s: &str) -> Result<ProviderArg, String> {
    match s.trim().to_ascii_lowercase().as_str() {
        "anthropic" => Ok(ProviderArg::Anthropic),
        "openai-compatible" | "openai_compatible" => Ok(ProviderArg::OpenAiCompatible),
        "openai" => Ok(ProviderArg::Openai),
        "codex" => Ok(ProviderArg::Codex),
        "chatgpt" => Ok(ProviderArg::Chatgpt),
        "opencode" => Ok(ProviderArg::Opencode),
        "openrouter" => Ok(ProviderArg::Openrouter),
        "subq" => Ok(ProviderArg::Subq),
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
    /// `--wire-api`: only `openai-compatible` has a choice.
    pub wire_api: Option<WireApi>,
    /// [`CODEX_OPT_IN_FLAG`] was given.
    pub allow_codex_token_reuse: bool,
    /// Where the Sign in with ChatGPT tokens are (`<state root>/agent/chatgpt.json`), for
    /// provider `chatgpt`.
    pub chatgpt_file: Option<&'a Path>,
    /// What `/login` and `/model` saved, used after the flags and the variables. `None`
    /// where only the environment counts (`crab acp`).
    pub saved: Option<&'a Saved>,
}

/// The providers `/login` saves a key for: hosted ones, each with its own address.
/// (`openai-compatible` has no address of its own; `codex` reads another program's
/// sign-in.)
pub const LOGIN_PROVIDERS: [ProviderArg; 5] = [
    ProviderArg::Anthropic,
    ProviderArg::Openai,
    ProviderArg::Opencode,
    ProviderArg::Openrouter,
    ProviderArg::Subq,
];

/// Saved settings, as [`resolve`] uses them. Read from files by `crate::settings`.
#[derive(Debug, Clone, Default)]
pub struct Saved {
    /// The default provider.
    pub provider: Option<ProviderArg>,
    /// The default model of each provider.
    pub models: Vec<(ProviderArg, String)>,
    /// Saved keys.
    pub keys: Vec<(ProviderArg, Secret)>,
}

impl Saved {
    #[must_use]
    pub fn model(&self, p: ProviderArg) -> Option<&str> {
        self.models
            .iter()
            .find(|(q, _)| *q == p)
            .map(|(_, m)| m.as_str())
    }

    #[must_use]
    pub fn key(&self, p: ProviderArg) -> Option<&Secret> {
        self.keys.iter().find(|(q, _)| *q == p).map(|(_, k)| k)
    }
}

/// A provider with every choice made.
#[derive(Debug, Clone)]
pub struct ResolvedProvider {
    pub provider: ProviderArg,
    pub wire: WireApi,
    pub base_url: String,
    pub model: String,
    /// The variable the key was read from.
    pub key_env: String,
    /// `None` only for `openai-compatible` without a key (a local server) and for `codex`.
    pub key: Option<Secret>,
    /// `codex` only: the file the Codex CLI stored its sign-in in. Not read here.
    pub codex_auth_file: Option<PathBuf>,
    /// `chatgpt` only: the file of crab's own ChatGPT sign-in. Only checked to exist here.
    pub chatgpt_file: Option<PathBuf>,
    /// The provider was not named: it follows from the one key that is set (or saved).
    pub inferred: bool,
    /// The provider comes from the saved settings (their default, or their only key).
    pub provider_saved: bool,
    /// The key is the one `/login` saved, not a variable's.
    pub key_saved: bool,
}

impl ResolvedProvider {
    /// One line for the start of a session. Never contains the key.
    #[must_use]
    pub fn notice(&self) -> String {
        let key = if let Some(f) = &self.codex_auth_file {
            format!("the Codex CLI's ChatGPT sign-in from {}", f.display())
        } else if let Some(f) = &self.chatgpt_file {
            format!(
                "ChatGPT plan, signed in as {} ({})",
                crate::names::NAME,
                f.display()
            )
        } else if self.key_saved {
            "key saved by /login".to_owned()
        } else if self.key.is_some() {
            format!("key from ${}", self.key_env)
        } else {
            "no key".to_owned()
        };
        // Said only where there is a choice.
        let wire = if self.provider == ProviderArg::OpenAiCompatible {
            format!(" ({} API)", self.wire.name())
        } else {
            String::new()
        };
        let why = match (self.inferred, self.provider_saved) {
            (true, true) => " (chosen because only its key is saved)".to_owned(),
            (true, false) => format!(" (chosen because only ${} is set)", self.key_env),
            (false, true) => " (saved default)".to_owned(),
            (false, false) => String::new(),
        };
        format!(
            "provider {}{wire}{why}: {}, model {}, {key}",
            self.provider.name(),
            self.base_url,
            self.model
        )
    }
}

/// Why [`resolve`] could not settle a provider. The two sign-in cases are their own
/// variants: a front end without a terminal (`crab acp`) answers them with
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
    /// Provider `chatgpt` and no sign-in in `file`.
    NotSignedIn { file: PathBuf },
    /// Everything else: an unknown provider, two keys and no choice, no base URL, no model.
    Invalid(String),
}

impl std::fmt::Display for ResolveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoKey => write!(
                f,
                "no API key: set {ANTHROPIC_KEY_ENV}, {OPENCODE_KEY_ENV}, \
                 {OPENROUTER_KEY_ENV} or {SUBQ_KEY_ENV} (environment or .env), or name a provider with \
                 --provider"
            ),
            Self::MissingKey { provider, key_env } => write!(
                f,
                "{key_env} is not set (the key for provider {}): export it or put it in a \
                 .env file",
                provider.name()
            ),
            Self::NotSignedIn { file } => write!(
                f,
                "provider chatgpt: not signed in ({} does not exist): run `{} login chatgpt`",
                file.display(),
                crate::names::NAME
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
/// Precedence, each on its own: a flag, then its `SANDCRAB_AGENT_*` variable, then the saved
/// settings (`req.saved`), then the provider's default. Without a named provider: the one
/// of `ANTHROPIC_API_KEY` / `OPENCODE_API_KEY` / `OPENROUTER_API_KEY` / `SUBQ_API_KEY` that is set; more
/// than one set is an error, never a silent pick; none set: the saved default provider, or
/// the provider of the only saved key. `openai`, `chatgpt` and `codex` are never inferred
/// from a variable: `OPENAI_API_KEY` is set on many machines for other tools. A saved key is used
/// only when no key variable is named and the provider's own variable is unset.
pub fn resolve(
    req: &ProviderRequest<'_>,
    lookup: &dyn Fn(&str) -> Option<String>,
) -> Result<ResolvedProvider, ResolveError> {
    let r = resolve_any_model(req, lookup)?;
    if r.model.is_empty() {
        return Err(no_default_model(r.provider).into());
    }
    Ok(r)
}

/// The error for a provider with no model chosen anywhere and none of its own.
#[must_use]
pub fn no_default_model(provider: ProviderArg) -> String {
    format!(
        "provider {} has no default model: --model (or {MODEL_ENV})",
        provider.name()
    )
}

/// [`resolve`] without the model check: a provider that has no default model and none
/// chosen comes back with an empty `model`, for a front end that can ask for one (the
/// command line on a terminal). Every other choice is settled exactly as in [`resolve`].
pub fn resolve_any_model(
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
    let saved = req.saved;
    let (provider, inferred, provider_saved) = match named {
        Some(p) => (p, false, false),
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
                [(ProviderArg::Anthropic, _)] => (ProviderArg::Anthropic, false, false),
                [(p, _)] => (*p, true, false),
                [] => match saved {
                    Some(Saved {
                        provider: Some(p), ..
                    }) => (*p, false, true),
                    Some(s) => match s.keys.as_slice() {
                        [(p, _)] => (*p, true, true),
                        [] => return Err(ResolveError::NoKey),
                        many => {
                            let names: Vec<&str> = many.iter().map(|(p, _)| p.name()).collect();
                            return Err(format!(
                                "keys are saved for {} and none is the default: choose with \
                                 --provider {} (or {PROVIDER_ENV})",
                                names.join(", "),
                                names.join("|")
                            )
                            .into());
                        }
                    },
                    None => return Err(ResolveError::NoKey),
                },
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

    let wire_named = match req.wire_api {
        Some(w) => Some(w),
        None => match get(WIRE_API_ENV) {
            Some(v) => Some(parse_wire_api(&v).map_err(|e| format!("{WIRE_API_ENV}: {e}"))?),
            None => None,
        },
    };
    let wire = match wire_named {
        Some(w) if provider == ProviderArg::OpenAiCompatible => w,
        Some(w) if w != provider.wire() => {
            return Err(format!(
                "provider {} speaks the {} API only: --wire-api (or {WIRE_API_ENV}) is a choice \
                 for --provider openai-compatible",
                provider.name(),
                provider.wire().name()
            )
            .into());
        }
        _ => provider.wire(),
    };

    let key_env_named = flag(req.api_key_env).or_else(|| get(API_KEY_ENV_ENV));
    let mut codex_auth_file = None;
    if provider == ProviderArg::Codex {
        if !req.allow_codex_token_reuse {
            return Err(format!(
                "provider codex reuses the ChatGPT sign-in that the Codex CLI stored. \
                 {CODEX_TERMS_FINDING}. To use it anyway, pass {CODEX_OPT_IN_FLAG}; otherwise \
                 use --provider openai with an API key"
            )
            .into());
        }
        if key_env_named.is_some() {
            return Err(format!(
                "provider codex reads the Codex CLI's sign-in, not a key variable: drop \
                 --api-key-env / {API_KEY_ENV_ENV}"
            )
            .into());
        }
        codex_auth_file = Some(codex_auth::auth_file(lookup).ok_or_else(|| {
            format!(
                "provider codex: neither {} nor HOME is set, so the Codex sign-in cannot be \
                 found",
                codex_auth::CODEX_HOME_ENV
            )
        })?);
    }
    let mut chatgpt_file = None;
    if provider == ProviderArg::Chatgpt {
        if key_env_named.is_some() {
            return Err(format!(
                "provider chatgpt uses the ChatGPT sign-in, not a key variable: drop \
                 --api-key-env / {API_KEY_ENV_ENV}"
            )
            .into());
        }
        // The tokens are issued for this API only: they go nowhere else.
        if let Some(u) = &base_url_given
            && u.trim_end_matches('/') != OPENAI_BASE_URL
        {
            return Err(format!(
                "provider chatgpt always uses {OPENAI_BASE_URL}: drop --base-url / {BASE_URL_ENV}"
            )
            .into());
        }
        let file = req.chatgpt_file.ok_or_else(|| {
            "provider chatgpt: the agent's state directory is unknown, so the sign-in cannot be \
             found"
                .to_owned()
        })?;
        if !super::siwc::signed_in(file) {
            return Err(ResolveError::NotSignedIn {
                file: file.to_path_buf(),
            });
        }
        chatgpt_file = Some(file.to_path_buf());
    }
    let key_env = key_env_named
        .clone()
        .unwrap_or_else(|| provider.default_key_env().to_owned());
    let mut key_saved = false;
    let key = if matches!(provider, ProviderArg::Codex | ProviderArg::Chatgpt) {
        None
    } else {
        get(&key_env).map(Secret::new).or_else(|| {
            let k = saved
                .filter(|_| key_env_named.is_none())
                .and_then(|s| s.key(provider))
                .cloned();
            key_saved = k.is_some();
            k
        })
    };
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
    if has_user_info(&base_url) {
        // Not quoted: the URL is printed at start-up and stored in the session's journal,
        // and what stands before the `@` is a credential.
        return Err(format!(
            "the base URL must not carry user info (`user:password@host`): give the key \
             through its variable (${key_env})"
        )
        .into());
    }

    let model = flag(req.model)
        .or_else(|| get(MODEL_ENV))
        .or_else(|| saved.and_then(|s| s.model(provider)).map(str::to_owned))
        .or_else(|| provider.default_model().map(str::to_owned))
        .unwrap_or_default();

    Ok(ResolvedProvider {
        provider,
        wire,
        base_url,
        model,
        key_env,
        key,
        codex_auth_file,
        chatgpt_file,
        inferred,
        provider_saved,
        key_saved,
    })
}

/// Does `url` name a user (and password) before its host?
#[must_use]
pub fn has_user_info(url: &str) -> bool {
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    authority.contains('@')
}

/// Request options that are not part of the provider choice.
#[derive(Debug, Clone, Default)]
pub struct ClientOptions {
    /// `None`: the Anthropic client's default; not sent at all on the OpenAI paths.
    pub max_tokens: Option<u32>,
    pub effort: Option<String>,
    /// Anthropic only: the server-side refusal fallback.
    pub fallback: bool,
    /// OpenAI paths only: send stored reasoning back with assistant messages. `None`: the
    /// default ([`echo_reasoning_default`] on Chat Completions; on on Responses).
    pub echo_reasoning: Option<bool>,
    /// OpenAI-compatible only: send `cache_control` breakpoints. `None`: the provider's
    /// default ([`cache_control_default`]).
    pub cache_control: Option<bool>,
    /// Responses only: ask for reasoning summaries. `None`: on.
    pub reasoning_summary: Option<bool>,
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
    match p.wire {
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
        WireApi::OpenAiResponses => Ok(Arc::new(OpenAiResponsesClient::new(
            openai_responses_config(p, opts)?,
        )?)),
    }
}

/// The Responses client configuration of a resolved provider: the preset's defaults, then
/// what the options say.
pub fn openai_responses_config(
    p: &ResolvedProvider,
    opts: &ClientOptions,
) -> Result<OpenAiResponsesConfig, LlmError> {
    let mut cfg = OpenAiResponsesConfig::new(&p.base_url, &p.model);
    cfg.provider = p.provider.name().to_owned();
    cfg.token = match (&p.codex_auth_file, &p.chatgpt_file) {
        (Some(file), _) => Some(Arc::new(CodexAuth::new(file)?) as Arc<dyn TokenSource>),
        (None, Some(file)) => {
            Some(Arc::new(SiwcAuth::new(file, Issuer::openai())?) as Arc<dyn TokenSource>)
        }
        (None, None) => p.key.clone().map(|k| {
            Arc::new(StaticKey::new(k, format!("${}", p.key_env))) as Arc<dyn TokenSource>
        }),
    };
    cfg.effort.clone_from(&opts.effort);
    cfg.echo_reasoning = opts.echo_reasoning.unwrap_or(true);
    cfg.reasoning_summary = opts.reasoning_summary.unwrap_or(true);
    cfg.max_output_tokens = opts.max_tokens;
    // One id per session: the cache key, and on the ChatGPT-backed endpoint the session.
    let session = uuid::Uuid::new_v4().to_string();
    match p.provider {
        ProviderArg::Openai => cfg.prompt_cache_key = Some(session),
        ProviderArg::Chatgpt => {
            // The plan endpoint takes the documented fields only, the system prompt in
            // `instructions`; `originator` comes with the token (`SiwcAuth::headers`).
            cfg.plan_restricted = true;
            cfg.instructions = Instructions::Field;
            cfg.prompt_cache_key = Some(session);
        }
        ProviderArg::Codex => {
            // What the Codex client sends there, under this client's own name: the prompt
            // as a developer message, no output limit, the session in headers.
            cfg.instructions = Instructions::DeveloperMessage;
            cfg.max_output_tokens = None;
            cfg.extra_headers = vec![
                ("originator".to_owned(), "sandcrab-agent".to_owned()),
                ("session-id".to_owned(), session.clone()),
            ];
            cfg.prompt_cache_key = Some(session);
        }
        // A compatible server is sent nothing it may not know.
        _ => {}
    }
    Ok(cfg)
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
            .to_string()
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
            .to_string()
            .to_string();
        assert!(e.contains("unknown provider `bedrock`"), "{e}");
    }

    #[test]
    fn saved_settings_come_after_flags_and_variables() {
        let saved = Saved {
            provider: Some(ProviderArg::Openrouter),
            models: vec![
                (ProviderArg::Openrouter, "saved/model".into()),
                (ProviderArg::Anthropic, "claude-saved".into()),
            ],
            keys: vec![
                (ProviderArg::Openrouter, Secret::new("or-saved")),
                (ProviderArg::Anthropic, Secret::new("ant-saved")),
            ],
        };
        let base = ProviderRequest {
            saved: Some(&saved),
            ..ProviderRequest::default()
        };
        let key = |p: &ResolvedProvider| p.key.as_ref().unwrap().expose().to_owned();

        // Nothing on the command line or in the environment: all of it is the saved one.
        let p = resolve(&base, &env(&[])).unwrap();
        assert_eq!(p.provider, ProviderArg::Openrouter);
        assert_eq!(
            (p.model.as_str(), key(&p).as_str()),
            ("saved/model", "or-saved")
        );
        assert!(p.provider_saved && p.key_saved && !p.inferred);
        let n = p.notice();
        assert!(
            n.contains("(saved default)") && n.contains("key saved by /login"),
            "{n}"
        );
        assert!(!n.contains("or-saved"), "{n}");

        // The variable names the provider: its saved key and model.
        let p = resolve(&base, &env(&[(PROVIDER_ENV, "anthropic")])).unwrap();
        assert_eq!(p.provider, ProviderArg::Anthropic);
        assert_eq!(
            (p.model.as_str(), key(&p).as_str()),
            ("claude-saved", "ant-saved")
        );
        assert!(!p.provider_saved && p.key_saved);
        // The flag beats the variable.
        let flag = ProviderRequest {
            provider: Some(ProviderArg::Openrouter),
            ..base
        };
        let p = resolve(&flag, &env(&[(PROVIDER_ENV, "anthropic")])).unwrap();
        assert_eq!(p.provider, ProviderArg::Openrouter);

        // A key in the environment beats the saved one, and a lone one also picks the
        // provider over the saved default.
        let p = resolve(&base, &env(&[(ANTHROPIC_KEY_ENV, "ant-env")])).unwrap();
        assert_eq!(p.provider, ProviderArg::Anthropic);
        assert_eq!(key(&p), "ant-env");
        assert!(!p.key_saved && !p.provider_saved);

        // Model: flag, then variable, then saved, then the provider's default.
        let p = resolve(&base, &env(&[(MODEL_ENV, "env/model")])).unwrap();
        assert_eq!(p.model, "env/model");
        let m = ProviderRequest {
            model: Some("flag/model"),
            ..base
        };
        let p = resolve(&m, &env(&[(MODEL_ENV, "env/model")])).unwrap();
        assert_eq!(p.model, "flag/model");
        let only_key = Saved {
            keys: vec![(ProviderArg::Anthropic, Secret::new("ant-saved"))],
            ..Saved::default()
        };
        let p = resolve(
            &ProviderRequest {
                saved: Some(&only_key),
                ..ProviderRequest::default()
            },
            &env(&[]),
        )
        .unwrap();
        assert_eq!(p.provider, ProviderArg::Anthropic);
        assert_eq!(p.model, anthropic::DEFAULT_MODEL);
        assert!(p.inferred && p.provider_saved && p.key_saved);
        assert!(
            p.notice().contains("only its key is saved"),
            "{}",
            p.notice()
        );

        // A key variable that is named is never replaced by a saved key.
        let named = ProviderRequest {
            api_key_env: Some("MY_KEY"),
            ..base
        };
        assert!(matches!(
            resolve(&named, &env(&[])),
            Err(ResolveError::MissingKey { .. })
        ));
        // A provider without a saved key needs its variable, as before.
        let oc = ProviderRequest {
            provider: Some(ProviderArg::Opencode),
            model: Some("m"),
            ..base
        };
        assert!(matches!(
            resolve(&oc, &env(&[])),
            Err(ResolveError::MissingKey { .. })
        ));
        // Two saved keys and no saved default: a choice, never a pick.
        let two = Saved {
            provider: None,
            ..saved.clone()
        };
        let e = resolve(
            &ProviderRequest {
                saved: Some(&two),
                ..ProviderRequest::default()
            },
            &env(&[]),
        )
        .unwrap_err()
        .to_string();
        assert!(
            e.contains("keys are saved for") && e.contains("--provider"),
            "{e}"
        );
        // Without saved settings (ACP): nothing changes.
        assert_eq!(
            resolve(&req(None), &env(&[])).unwrap_err(),
            ResolveError::NoKey
        );
    }

    #[test]
    fn a_provider_with_no_model_anywhere_resolves_empty_for_a_front_end_to_ask() {
        let vars = [(OPENROUTER_KEY_ENV, KEY)];
        let lookup = |k: &str| {
            vars.iter()
                .find(|(n, _)| *n == k)
                .map(|(_, v)| (*v).to_owned())
        };
        let req = ProviderRequest {
            provider: Some(ProviderArg::Openrouter),
            ..ProviderRequest::default()
        };
        // `resolve` keeps its error; the lenient one hands the choice back empty.
        let err = resolve(&req, &lookup).unwrap_err();
        assert_eq!(
            err,
            ResolveError::Invalid(no_default_model(ProviderArg::Openrouter))
        );
        assert!(err.to_string().contains("has no default model"), "{err}");
        let r = resolve_any_model(&req, &lookup).unwrap();
        assert_eq!(r.provider, ProviderArg::Openrouter);
        assert!(r.model.is_empty());
        // A model from anywhere settles it, in both.
        let req = ProviderRequest {
            provider: Some(ProviderArg::Openrouter),
            model: Some("some/model"),
            ..ProviderRequest::default()
        };
        assert_eq!(resolve(&req, &lookup).unwrap().model, "some/model");
        assert_eq!(
            resolve_any_model(&req, &lookup).unwrap().model,
            "some/model"
        );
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
            ..ProviderRequest::default()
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
            ..ProviderRequest::default()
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
            .to_string()
            .to_string();
        assert!(e.contains("no provider"), "{e}");
        let r = ProviderRequest {
            provider: Some(ProviderArg::OpenAiCompatible),
            base_url: Some("localhost:11434"),
            model: Some("m"),
            ..ProviderRequest::default()
        };
        assert!(
            resolve(&r, &none)
                .unwrap_err()
                .to_string()
                .to_string()
                .contains("http://")
        );
        // Hosted providers always need their key.
        let e = resolve(&req(Some(ProviderArg::Opencode)), &none)
            .unwrap_err()
            .to_string()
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
        use ProviderArg::{Anthropic, Codex, OpenAiCompatible, Openai, Opencode, Openrouter};
        assert!(echo_reasoning_default(Openrouter));
        assert!(cache_control_default(
            Openrouter,
            "anthropic/claude-haiku-5.5"
        ));
        assert!(!cache_control_default(Openrouter, "openai/gpt-5.4-nano"));
        for p in [Anthropic, OpenAiCompatible, Opencode, Openai, Codex] {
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

    #[tokio::test]
    async fn subq_resolves_from_flag_env_and_lone_key() {
        let subq = parse_provider("subq").unwrap();
        let vars = [("SUBQ_API_KEY", KEY)];
        for (flag, variable) in [(Some(subq), None), (None, Some(PROVIDER_ENV)), (None, None)] {
            let mut vars = vars.to_vec();
            if let Some(variable) = variable {
                vars.push((variable, "subq"));
                vars.push((ANTHROPIC_KEY_ENV, "another-key"));
            }
            let r = ProviderRequest {
                provider: flag,
                model: Some("subq-savant-1.4"),
                ..ProviderRequest::default()
            };
            let lookup = env(&vars);
            let p = resolve(&r, &|name| crate::names::read(name, &lookup)).unwrap();
            assert_eq!(p.provider, subq);
            assert_eq!(p.inferred, flag.is_none() && variable.is_none());
            assert_eq!(p.wire, WireApi::OpenAiChat);
            assert_eq!(p.key_env, "SUBQ_API_KEY");
            assert_eq!(p.base_url, "https://api.subq.ai/v1");
            assert_eq!(p.model, "subq-savant-1.4");
            let cfg = openai_chat_config(&p, &ClientOptions::default());
            assert_eq!(cfg.token.unwrap().token().await.unwrap().expose(), KEY);
        }

        let missing = resolve(&req(Some(subq)), &env(&[])).unwrap_err();
        assert!(
            matches!(missing, ResolveError::MissingKey { key_env, .. } if key_env == "SUBQ_API_KEY")
        );
        let no_model = resolve(&req(None), &env(&vars)).unwrap_err().to_string();
        assert!(no_model.contains("provider subq has no default model"));
        let both = [("SUBQ_API_KEY", KEY), (ANTHROPIC_KEY_ENV, "another-key")];
        let ambiguous = resolve(&req(None), &env(&both)).unwrap_err().to_string();
        assert!(ambiguous.contains("SUBQ_API_KEY") && ambiguous.contains("--provider"));
    }

    #[test]
    fn provider_names_parse() {
        for p in [
            ProviderArg::Anthropic,
            ProviderArg::OpenAiCompatible,
            ProviderArg::Opencode,
            ProviderArg::Openrouter,
            ProviderArg::Subq,
            ProviderArg::Openai,
            ProviderArg::Codex,
        ] {
            assert_eq!(parse_provider(p.name()).unwrap(), p);
        }
        // `openai` is the OpenAI API (Responses), no longer another name for a compatible
        // Chat Completions server.
        assert_eq!(parse_provider("OpenAI").unwrap(), ProviderArg::Openai);
        assert_eq!(
            parse_provider("openai_compatible").unwrap(),
            ProviderArg::OpenAiCompatible
        );
        assert!(parse_provider("rig").is_err());
        assert_eq!(
            parse_wire_api("Responses").unwrap(),
            WireApi::OpenAiResponses
        );
        assert_eq!(parse_wire_api("chat").unwrap(), WireApi::OpenAiChat);
        assert!(parse_wire_api("messages").is_err());
    }

    #[test]
    fn openai_is_responses_with_a_key_and_is_never_inferred() {
        let vars = [(OPENAI_KEY_ENV, KEY)];
        // The key alone selects nothing: many machines have it for other tools.
        let e = resolve(&req(None), &env(&vars)).unwrap_err().to_string();
        assert!(e.contains("no API key"), "{e}");
        let both = [(OPENAI_KEY_ENV, KEY), (ANTHROPIC_KEY_ENV, "sk-ant-x")];
        let p = resolve(&req(None), &env(&both)).unwrap();
        assert_eq!(p.provider, ProviderArg::Anthropic);

        let e = resolve(&req(Some(ProviderArg::Openai)), &env(&vars))
            .unwrap_err()
            .to_string();
        assert!(e.contains("no default model"), "{e}");
        let r = ProviderRequest {
            provider: Some(ProviderArg::Openai),
            model: Some("gpt-example"),
            ..ProviderRequest::default()
        };
        let e = resolve(&r, &env(&[])).unwrap_err().to_string();
        assert!(e.contains("OPENAI_API_KEY is not set"), "{e}");
        let p = resolve(&r, &env(&vars)).unwrap();
        assert_eq!(p.wire, WireApi::OpenAiResponses);
        assert_eq!(p.base_url, OPENAI_BASE_URL);
        assert!(p.codex_auth_file.is_none());
        let n = p.notice();
        assert!(
            n.contains("provider openai:") && n.contains("key from $OPENAI_API_KEY"),
            "{n}"
        );
        assert!(!format!("{p:?} {n}").contains(KEY));

        let opts = ClientOptions {
            max_tokens: Some(4096),
            effort: Some("high".into()),
            ..ClientOptions::default()
        };
        let cfg = openai_responses_config(&p, &opts).unwrap();
        assert_eq!(cfg.provider, "openai");
        assert_eq!(cfg.instructions, Instructions::Field);
        assert!(cfg.echo_reasoning && cfg.reasoning_summary);
        assert_eq!(cfg.max_output_tokens, Some(4096));
        assert_eq!(cfg.effort.as_deref(), Some("high"));
        assert!(cfg.prompt_cache_key.is_some() && cfg.extra_headers.is_empty());
        assert!(!format!("{cfg:?}").contains(KEY));
        let off = ClientOptions {
            echo_reasoning: Some(false),
            reasoning_summary: Some(false),
            ..ClientOptions::default()
        };
        let cfg = openai_responses_config(&p, &off).unwrap();
        assert!(!cfg.echo_reasoning && !cfg.reasoning_summary);

        // The journal records this name and URL; a resume on another provider is refused.
        let c = build_client(&p, &ClientOptions::default()).unwrap();
        assert_eq!(c.provider().name, "openai");
        assert_eq!(c.provider().base_url, OPENAI_BASE_URL);
        assert_eq!(c.model(), "gpt-example");

        // Its wire API is fixed.
        let chat = ProviderRequest {
            wire_api: Some(WireApi::OpenAiChat),
            ..r
        };
        let e = resolve(&chat, &env(&vars)).unwrap_err().to_string();
        assert!(e.contains("speaks the responses API only"), "{e}");
        let same = ProviderRequest {
            wire_api: Some(WireApi::OpenAiResponses),
            ..r
        };
        assert!(resolve(&same, &env(&vars)).is_ok());
    }

    #[test]
    fn a_compatible_server_can_be_spoken_to_in_responses() {
        let r = ProviderRequest {
            provider: Some(ProviderArg::OpenAiCompatible),
            base_url: Some("http://127.0.0.1:8000/v1"),
            model: Some("local"),
            ..ProviderRequest::default()
        };
        let none = env(&[]);
        let p = resolve(&r, &none).unwrap();
        assert_eq!(p.wire, WireApi::OpenAiChat);
        assert!(p.notice().contains("openai-compatible (chat API)"));

        let responses = ProviderRequest {
            wire_api: Some(WireApi::OpenAiResponses),
            ..r
        };
        let p = resolve(&responses, &none).unwrap();
        assert_eq!(p.wire, WireApi::OpenAiResponses);
        assert!(p.notice().contains("openai-compatible (responses API)"));
        assert!(p.key.is_none());
        let cfg = openai_responses_config(&p, &ClientOptions::default()).unwrap();
        // Nothing a compatible server may not know: no cache key, no extra header.
        assert!(cfg.token.is_none() && cfg.prompt_cache_key.is_none());
        assert!(cfg.extra_headers.is_empty());
        let c = build_client(&p, &ClientOptions::default()).unwrap();
        assert_eq!(c.provider().name, "openai-compatible");

        // The variable works like the flag; the flag wins.
        let vars = [(WIRE_API_ENV, "responses")];
        assert_eq!(
            resolve(&r, &env(&vars)).unwrap().wire,
            WireApi::OpenAiResponses
        );
        let chat = ProviderRequest {
            wire_api: Some(WireApi::OpenAiChat),
            ..r
        };
        assert_eq!(
            resolve(&chat, &env(&vars)).unwrap().wire,
            WireApi::OpenAiChat
        );
        let e = resolve(&r, &env(&[(WIRE_API_ENV, "grpc")]))
            .unwrap_err()
            .to_string();
        assert!(
            e.contains("SANDCRAB_AGENT_WIRE_API") && e.contains("chat|responses"),
            "{e}"
        );
        // Not a choice for a provider with one wire API.
        let anthropic = ProviderRequest {
            provider: Some(ProviderArg::Anthropic),
            wire_api: Some(WireApi::OpenAiResponses),
            ..ProviderRequest::default()
        };
        let e = resolve(&anthropic, &env(&[(ANTHROPIC_KEY_ENV, "k")]))
            .unwrap_err()
            .to_string();
        assert!(e.contains("speaks the messages API only"), "{e}");
    }

    #[test]
    fn chatgpt_uses_the_sign_in_and_is_never_inferred() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("chatgpt.json");
        let r = ProviderRequest {
            provider: Some(ProviderArg::Chatgpt),
            chatgpt_file: Some(&file),
            ..ProviderRequest::default()
        };
        // Not signed in: its own error, which names the way to sign in.
        let e = resolve_any_model(&r, &env(&[])).unwrap_err();
        assert_eq!(e, ResolveError::NotSignedIn { file: file.clone() });
        assert!(e.to_string().contains("crab login chatgpt"), "{e}");

        std::fs::write(&file, "{}").unwrap();
        let vars = [(OPENAI_KEY_ENV, KEY)];
        let p = resolve_any_model(&r, &env(&vars)).unwrap();
        assert_eq!(p.wire, WireApi::OpenAiResponses);
        assert_eq!(p.base_url, OPENAI_BASE_URL);
        assert_eq!(p.model, "", "no default model");
        assert!(
            p.key.is_none(),
            "the API key in the environment is not read"
        );
        assert_eq!(p.chatgpt_file.as_deref(), Some(file.as_path()));
        assert!(resolve(&r, &env(&vars)).is_err(), "a model is needed");

        // Never inferred from a key, and never from the sign-in alone.
        assert!(matches!(
            resolve(&req(None), &env(&vars)),
            Err(ResolveError::NoKey)
        ));
        let other = ProviderRequest {
            base_url: Some("https://proxy.example/v1"),
            ..r
        };
        let e = resolve_any_model(&other, &env(&[]))
            .unwrap_err()
            .to_string();
        assert!(e.contains("always uses"), "{e}");
        let keyed = ProviderRequest {
            api_key_env: Some(OPENAI_KEY_ENV),
            ..r
        };
        let e = resolve_any_model(&keyed, &env(&vars))
            .unwrap_err()
            .to_string();
        assert!(e.contains("not a key variable"), "{e}");

        let named = ProviderRequest {
            model: Some("gpt-6-luna"),
            ..r
        };
        let p = resolve(&named, &env(&[])).unwrap();
        let n = p.notice();
        assert!(
            n.starts_with("provider chatgpt: https://api.openai.com/v1, model gpt-6-luna, ")
                && n.contains("ChatGPT plan, signed in as crab"),
            "{n}"
        );
        let opts = ClientOptions {
            max_tokens: Some(4096),
            ..ClientOptions::default()
        };
        let cfg = openai_responses_config(&p, &opts).unwrap();
        assert_eq!(cfg.provider, "chatgpt");
        assert!(cfg.plan_restricted);
        assert_eq!(cfg.instructions, Instructions::Field);
        assert_eq!(cfg.max_output_tokens, Some(4096), "accepted by the plan");
        assert!(cfg.prompt_cache_key.is_some());
        assert!(cfg.extra_headers.is_empty());
        let t = cfg.token.as_ref().unwrap();
        assert!(t.origin().contains("chatgpt.json"), "{}", t.origin());
        assert_eq!(t.headers(), [("originator".to_owned(), "crab".to_owned())]);
    }

    #[test]
    fn codex_needs_the_opt_in_and_reads_no_key() {
        let vars = [("HOME", "/home/dev"), (OPENAI_KEY_ENV, KEY)];
        let r = ProviderRequest {
            provider: Some(ProviderArg::Codex),
            model: Some("gpt-example"),
            ..ProviderRequest::default()
        };
        // Without the flag: refused, with the finding and the way on.
        let e = resolve(&r, &env(&vars)).unwrap_err().to_string();
        assert!(
            e.contains("published terms do not allow")
                && e.contains(CODEX_OPT_IN_FLAG)
                && e.contains("--provider openai"),
            "{e}"
        );
        let allowed = ProviderRequest {
            allow_codex_token_reuse: true,
            ..r
        };
        let p = resolve(&allowed, &env(&vars)).unwrap();
        assert_eq!(p.wire, WireApi::OpenAiResponses);
        assert_eq!(p.base_url, CODEX_BASE_URL);
        // The API key in the environment is not read on this path.
        assert!(p.key.is_none());
        assert_eq!(
            p.codex_auth_file.as_deref(),
            Some(std::path::Path::new("/home/dev/.codex/auth.json"))
        );
        let n = p.notice();
        assert!(
            n.contains("provider codex:") && n.contains("/home/dev/.codex/auth.json"),
            "{n}"
        );
        let with_home = [
            ("HOME", "/home/dev"),
            (codex_auth::CODEX_HOME_ENV, "/srv/codex"),
        ];
        let p2 = resolve(&allowed, &env(&with_home)).unwrap();
        assert_eq!(
            p2.codex_auth_file.as_deref(),
            Some(std::path::Path::new("/srv/codex/auth.json"))
        );
        assert!(
            resolve(&allowed, &env(&[]))
                .unwrap_err()
                .to_string()
                .contains("HOME")
        );
        let keyed = ProviderRequest {
            api_key_env: Some("OPENAI_API_KEY"),
            ..allowed
        };
        let e = resolve(&keyed, &env(&vars)).unwrap_err().to_string();
        assert!(e.contains("not a key variable"), "{e}");

        // Built without touching the file; what the preset sends is fixed here.
        let opts = ClientOptions {
            max_tokens: Some(4096),
            ..ClientOptions::default()
        };
        let cfg = openai_responses_config(&p, &opts).unwrap();
        assert_eq!(cfg.provider, "codex");
        assert_eq!(cfg.instructions, Instructions::DeveloperMessage);
        assert_eq!(cfg.max_output_tokens, None, "not a field of this endpoint");
        let header = |name: &str| {
            cfg.extra_headers
                .iter()
                .find(|(h, _)| h == name)
                .map(|(_, v)| v.clone())
        };
        assert_eq!(header("originator").as_deref(), Some("sandcrab-agent"));
        assert_eq!(header("session-id"), cfg.prompt_cache_key);
        let origin = cfg.token.as_ref().unwrap().origin();
        assert!(origin.contains("/home/dev/.codex/auth.json"), "{origin}");
        let c = build_client(&p, &ClientOptions::default()).unwrap();
        assert_eq!(c.provider().name, "codex");
        assert_eq!(c.provider().base_url, CODEX_BASE_URL);
    }
}
