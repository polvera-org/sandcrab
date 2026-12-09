//! The `[vercel]` table of the server config, the provider token and image references
//! (design §5.5, §5.6).
//!
//! ```toml
//! [vercel]
//! team_id = "team_…"
//! project_id = "prj_…"
//! token_file = "/etc/sandcrab/vercel-token"   # 0600; or SANDCRAB_VERCEL_TOKEN
//! region = "iad1"
//! crabd_port = 7070
//! max_session_secs = 86400
//! default_vcpu = 2
//! sandbox_user = "1001:1001"                  # who crabd serve and every tool run as
//! # command_user_uid = 0                      # the provider's command user: default 0 (root)
//!                                             # in image mode, 1000 (with sudo) in upload mode
//! allow_command_user = false                  # may a sandbox run as that user
//! # crabd = "upload"                          # development only, with crabd_path and crabd_sha256
//!
//! [vercel.images]
//! base = "<repo>@sha256:<digest>"
//! ```
//!
//! The token is never in the config file: an inline `token` key is an unknown field and
//! refuses the whole table. It comes from `token_file` (which must not be readable by group
//! or others) or, when no file is named, from the environment.

use std::collections::BTreeMap;
use std::fmt;
use std::fs::File;
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use sandcrab_core::{ReconnectPolicy, UserSpec};
use serde::Deserialize;

use crate::error::{Result, VercelError};
use crate::limits::Limits;

/// The environment variable read when `token_file` is not set.
pub const TOKEN_ENV: &str = "SANDCRAB_VERCEL_TOKEN";

/// The provider's API.
pub const DEFAULT_API_BASE: &str = "https://api.vercel.com";

/// A token file larger than this is not a token.
const TOKEN_FILE_MAX: u64 = 8 * 1024;

/// The provider token. `Debug` is redacted, there is no `Display`, and the value leaves this
/// type only inside the `Authorization` header.
#[derive(Clone, PartialEq, Eq)]
pub struct Token(Arc<str>);

impl Token {
    /// Surrounding whitespace is dropped (a file ends in a newline). Refused: empty, or
    /// anything that is not printable ASCII without spaces, which could not be a header value.
    pub fn new(raw: &str) -> Result<Self> {
        let token = raw.trim();
        if token.is_empty() {
            return Err(VercelError::Credentials("the token is empty".into()));
        }
        if !token.bytes().all(|b| b.is_ascii_graphic()) {
            return Err(VercelError::Credentials(
                "the token holds characters that cannot be in a header (expected printable ASCII, no spaces)"
                    .into(),
            ));
        }
        Ok(Self(Arc::from(token)))
    }

    pub(crate) fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Token {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Token(<redacted>)")
    }
}

/// Read the token from a file. Refused: not a regular file, readable or writable by group or
/// others, empty, or too large. The mode is read from the open file, not from the path.
pub fn read_token_file(path: &Path) -> Result<Token> {
    let at =
        |what: &str| VercelError::Credentials(format!("token file {}: {what}", path.display()));
    let file = File::open(path).map_err(|e| at(&e.to_string()))?;
    let meta = file.metadata().map_err(|e| at(&e.to_string()))?;
    if !meta.is_file() {
        return Err(at("not a regular file"));
    }
    let mode = meta.mode() & 0o777;
    if mode & 0o077 != 0 {
        return Err(at(&format!(
            "mode {mode:04o} lets group or others in; it must be 0600 (chmod 600)"
        )));
    }
    let mut raw = String::new();
    file.take(TOKEN_FILE_MAX + 1)
        .read_to_string(&mut raw)
        .map_err(|e| at(&e.to_string()))?;
    if raw.len() as u64 > TOKEN_FILE_MAX {
        return Err(at("too large to be a token"));
    }
    Token::new(&raw).map_err(|e| match e {
        VercelError::Credentials(m) => at(&m),
        other => other,
    })
}

/// An image in the provider's registry, pinned by content digest:
/// `<repository>@sha256:<64 hex digits>`. A reference by tag is refused: a tag can move.
#[derive(Clone, PartialEq, Eq, Deserialize)]
#[serde(try_from = "String")]
pub struct ImageRef {
    reference: String,
    at: usize,
}

impl ImageRef {
    pub fn parse(reference: &str) -> Result<Self> {
        let bad = |why: &str| {
            VercelError::Config(format!(
                "image `{reference}`: {why}; expected `<repository>@sha256:<64 hex digits>`"
            ))
        };
        let Some((repository, digest)) = reference.split_once('@') else {
            return Err(bad("no digest (a tag is not a pin)"));
        };
        if repository.is_empty()
            || !repository
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"/._:-".contains(&b))
        {
            return Err(bad("invalid repository"));
        }
        let Some(hex) = digest.strip_prefix("sha256:") else {
            return Err(bad("the digest must be sha256"));
        };
        if hex.len() != 64 || !hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
            return Err(bad("the digest is not 64 lowercase hex digits"));
        }
        Ok(Self {
            reference: reference.to_owned(),
            at: repository.len(),
        })
    }

    /// The whole reference, as sent in the create call.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.reference
    }

    #[must_use]
    pub fn repository(&self) -> &str {
        &self.reference[..self.at]
    }

    /// `sha256:<hex>`.
    #[must_use]
    pub fn digest(&self) -> &str {
        &self.reference[self.at + 1..]
    }

    /// Whether the image a sandbox reports (`<repository>@sha256:<hex>`) is this content.
    #[must_use]
    pub fn matches_reported(&self, reported: &str) -> bool {
        reported
            .rsplit_once('@')
            .is_some_and(|(_, digest)| digest == self.digest())
    }
}

impl TryFrom<String> for ImageRef {
    type Error = VercelError;
    fn try_from(s: String) -> Result<Self> {
        Self::parse(&s)
    }
}

impl fmt::Debug for ImageRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ImageRef({})", self.reference)
    }
}

impl fmt::Display for ImageRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.reference)
    }
}

/// An entry of `[vercel.images]`: the image, and the `ENV` it was built with.
///
/// ```toml
/// [vercel.images]
/// base = "<repo>@sha256:<digest>"            # no ENV recorded
///
/// [vercel.images.python]                     # as templates/push-vercel.sh prints it
/// image = "<repo>@sha256:<digest>"
/// env = ["PATH=/usr/local/bin:/usr/bin:/bin", "HOME=/home/sandcrab"]
/// ```
///
/// `crabd prepare` starts `crabd serve` with a cleared environment, so the image's `ENV`
/// reaches commands only through the prepare config ([`Self::sandbox_env`]). The registry
/// holds the image, not this host, so the `ENV` cannot be read at spawn: it is recorded when
/// the image is pushed, next to its digest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TemplateImage {
    pub image: ImageRef,
    /// The image's `Config.Env` (`KEY=value` entries, as `docker image inspect` gives them).
    /// `None`: not recorded, and commands run without it (`HOME` is then the working
    /// directory). `Some(empty)`: the image sets no `ENV`.
    pub env: Option<Vec<String>>,
}

impl TemplateImage {
    /// The image's `ENV` with `caller` on top: a caller value wins, as `docker run --env`
    /// does over the image's `ENV`, and a later image entry wins over an earlier one. The
    /// same rule as the microVM backends (`sandcrab_rootfs::sandbox_env`).
    #[must_use]
    pub fn sandbox_env(&self, caller: &BTreeMap<String, String>) -> BTreeMap<String, String> {
        let mut env: BTreeMap<String, String> = self
            .env
            .iter()
            .flatten()
            .filter_map(|entry| entry.split_once('='))
            .map(|(name, value)| (name.to_owned(), value.to_owned()))
            .collect();
        env.extend(caller.iter().map(|(k, v)| (k.clone(), v.clone())));
        env
    }

    fn check_env(env: &[String]) -> std::result::Result<(), String> {
        for entry in env {
            match entry.split_once('=') {
                Some((name, value))
                    if !name.is_empty() && !name.contains('\0') && !value.contains('\0') => {}
                _ => {
                    return Err(format!(
                        "env entry `{}`: expected `NAME=value` with a name and no NUL byte",
                        entry.escape_debug()
                    ));
                }
            }
        }
        Ok(())
    }
}

impl From<ImageRef> for TemplateImage {
    fn from(image: ImageRef) -> Self {
        Self { image, env: None }
    }
}

impl<'de> Deserialize<'de> for TemplateImage {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Table {
            image: ImageRef,
            env: Option<Vec<String>>,
        }

        struct Visitor;
        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = TemplateImage;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("an image reference, or a table with `image` and `env`")
            }

            fn visit_str<E: serde::de::Error>(
                self,
                s: &str,
            ) -> std::result::Result<Self::Value, E> {
                ImageRef::parse(s).map(Into::into).map_err(E::custom)
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                map: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                let Table { image, env } =
                    Table::deserialize(serde::de::value::MapAccessDeserializer::new(map))?;
                if let Some(env) = &env {
                    TemplateImage::check_env(env).map_err(|why| {
                        serde::de::Error::custom(format!("image `{image}`: {why}"))
                    })?;
                }
                Ok(TemplateImage { image, env })
            }
        }

        d.deserialize_any(Visitor)
    }
}

/// How `crabd` gets into a sandbox. Never chosen automatically, and never a fallback for
/// the other.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CrabdDelivery {
    /// The image carries `crabd` at `/opt/sandcrab/crabd`: the pinned template image pushed
    /// by `templates/push-vercel.sh` (verified against the provider on 2026-12-03).
    #[default]
    Image,
    /// Development only: a local `crabd`, checked against its SHA-256 pin, is uploaded into
    /// every sandbox, onto the provider's managed image. About 1.4 s more per spawn.
    Upload,
}

/// [`CrabdDelivery`] with what the mode needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CrabdSource {
    Image,
    Upload {
        /// A static `linux/amd64` `crabd` on this host.
        path: PathBuf,
        /// Its pinned SHA-256, 64 lowercase hex digits. The backend checks it before upload.
        sha256: String,
    },
}

/// The `[vercel]` table.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VercelConfig {
    pub team_id: String,
    pub project_id: String,
    /// The file holding the token. Without it the token comes from [`TOKEN_ENV`].
    #[serde(default)]
    pub token_file: Option<PathBuf>,
    #[serde(default = "default_region")]
    pub region: String,
    /// The guest port `crabd serve --ws` listens on, exposed as the sandbox's one port URL.
    #[serde(default = "default_crabd_port")]
    pub crabd_port: u16,
    /// The plan's session limit; caps `limits.max_ttl_secs`.
    #[serde(default = "default_max_session_secs")]
    pub max_session_secs: u64,
    #[serde(default = "default_vcpu")]
    pub default_vcpu: u32,
    /// The user `crabd serve`, and so every tool and process, runs as when a sandbox asks for
    /// none. It must not be the user the provider runs commands as
    /// ([`Self::command_user`]): that one is root or has `sudo`, and could undo the seal of a
    /// read-only mount. A uid without a passwd entry is fine.
    #[serde(default = "default_sandbox_user")]
    pub sandbox_user: UserSpec,
    /// The uid the provider runs commands as: the image's `USER`, root when it sets none.
    /// Unset, [`Self::command_user`] picks it by mode. A user other than root needs
    /// password-less `sudo` in the image (the managed images give uid 1000 that), so a
    /// sandbox whose tools run as it is root in its microVM either way: it can undo the seal
    /// of a read-only mount and replace `crabd`.
    #[serde(default)]
    pub command_user_uid: Option<u32>,
    /// Let a sandbox run as [`Self::command_user_uid`], whether a caller names it or
    /// [`Self::sandbox_user`] does. Off by default: such a sandbox is refused.
    #[serde(default)]
    pub allow_command_user: bool,
    #[serde(default)]
    pub crabd: CrabdDelivery,
    /// Only with `crabd = "upload"`.
    #[serde(default)]
    pub crabd_path: Option<PathBuf>,
    /// Only with `crabd = "upload"`.
    #[serde(default)]
    pub crabd_sha256: Option<String>,
    /// Template name to image, with the `ENV` recorded at push.
    #[serde(default)]
    pub images: BTreeMap<String, TemplateImage>,
    /// Another API endpoint: `https://…`, or `http://` on loopback (the fake provider).
    #[serde(default)]
    pub api_base: Option<String>,
    /// Tests only: how long a dropped control connection is retried before the provider is
    /// asked whether the sandbox still runs (default 30 s). Refused unless `api_base` is
    /// `http://` on loopback, which only a fake provider is: against the real one a short
    /// budget would give up sandboxes, and the work in them, over a brief network fault.
    #[serde(default)]
    pub reconnect_budget_secs: Option<u64>,
    #[serde(default)]
    pub limits: Limits,
}

fn default_region() -> String {
    "iad1".into()
}
fn default_crabd_port() -> u16 {
    7070
}
fn default_max_session_secs() -> u64 {
    86_400
}
fn default_vcpu() -> u32 {
    2
}
fn default_sandbox_user() -> UserSpec {
    UserSpec::new(1001, 1001)
}
/// The command user of the managed images (`ubuntu`, or `vercel-sandbox` on the legacy
/// runtime), who has password-less `sudo`.
pub const MANAGED_IMAGE_COMMAND_UID: u32 = 1000;

/// The provider's rule for `resources.vcpus`: 1, or an even number. The plan's maximum is
/// the provider's to enforce.
#[must_use]
pub fn valid_vcpus(vcpus: u32) -> bool {
    vcpus == 1 || (vcpus >= 2 && vcpus.is_multiple_of(2))
}

/// Check an API base and return it without a trailing slash. Plain HTTP is accepted on
/// loopback only: anywhere else it would send the token in clear.
pub fn check_api_base(base: &str) -> Result<String> {
    let bad = |why: &str| VercelError::Config(format!("api_base `{base}`: {why}"));
    let trimmed = base.trim_end_matches('/');
    let (plain, rest) = if let Some(rest) = trimmed.strip_prefix("https://") {
        (false, rest)
    } else if let Some(rest) = trimmed.strip_prefix("http://") {
        (true, rest)
    } else {
        return Err(bad("must start with https://"));
    };
    if rest.is_empty() || rest.contains(['/', '?', '#', '@']) || rest.contains(char::is_whitespace)
    {
        return Err(bad("must be a scheme and a host, with an optional port"));
    }
    if plain {
        let host = match rest.strip_prefix('[') {
            Some(v6) => v6.split(']').next().unwrap_or_default(),
            None => rest.rsplit_once(':').map_or(rest, |(host, _)| host),
        };
        let loopback = host == "localhost"
            || host
                .parse::<std::net::IpAddr>()
                .is_ok_and(|ip| ip.is_loopback());
        if !loopback {
            return Err(bad("plain http is accepted on loopback only"));
        }
    }
    Ok(trimmed.to_owned())
}

impl VercelConfig {
    /// A config with the defaults of the table above.
    #[must_use]
    pub fn new(team_id: impl Into<String>, project_id: impl Into<String>) -> Self {
        Self {
            team_id: team_id.into(),
            project_id: project_id.into(),
            token_file: None,
            region: default_region(),
            crabd_port: default_crabd_port(),
            max_session_secs: default_max_session_secs(),
            default_vcpu: default_vcpu(),
            sandbox_user: default_sandbox_user(),
            command_user_uid: None,
            allow_command_user: false,
            crabd: CrabdDelivery::Image,
            crabd_path: None,
            crabd_sha256: None,
            images: BTreeMap::new(),
            api_base: None,
            reconnect_budget_secs: None,
            limits: Limits::default(),
        }
    }

    /// The uid the provider runs commands as: `command_user_uid`, else by mode. In image mode
    /// root: Sandcrab's template images set no `USER`, and the provider then runs commands
    /// as root (verified 2026-12-03, risk R13). In upload mode uid 1000, the managed images'
    /// user with `sudo`.
    #[must_use]
    pub fn command_user(&self) -> u32 {
        self.command_user_uid.unwrap_or(match self.crabd {
            CrabdDelivery::Image => 0,
            CrabdDelivery::Upload => MANAGED_IMAGE_COMMAND_UID,
        })
    }

    /// Whether `crabd prepare` and `crabd seal` go through the image's `sudo`: only when the
    /// command user is not root. The provider's `sudo: true` runs the image's own `sudo`
    /// binary and fails with `executable_not_found` on an image without one.
    #[must_use]
    pub fn needs_sudo(&self) -> bool {
        self.command_user() != 0
    }

    /// May a sandbox run as `user`? Not as the provider's command user, which is root or has
    /// `sudo`, unless `allow_command_user` says so. The error is the reason.
    pub fn check_user(&self, user: UserSpec) -> std::result::Result<(), String> {
        if user.uid == self.command_user() && !self.allow_command_user {
            return Err(format!(
                "uid {} is the user the provider runs commands as, who is root or has `sudo`: \
                 tools would be root in the sandbox and could undo the seal of a read-only \
                 mount (set `allow_command_user = true` in `[vercel]` to allow it)",
                user.uid
            ));
        }
        Ok(())
    }

    /// Everything that can be checked without the token and without the network.
    pub fn validate(&self) -> Result<()> {
        let bad = |m: String| Err(VercelError::Config(m));
        let id_ok = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_graphic());
        if !id_ok(&self.team_id) {
            return bad("team_id is empty or not printable ASCII".into());
        }
        if !id_ok(&self.project_id) {
            return bad("project_id is empty or not printable ASCII".into());
        }
        if !id_ok(&self.region) {
            return bad("region is empty or not printable ASCII".into());
        }
        if self.crabd_port == 0 {
            return bad("crabd_port must not be 0".into());
        }
        if self.max_session_secs == 0 {
            return bad("max_session_secs must not be 0".into());
        }
        if !valid_vcpus(self.default_vcpu) {
            return bad(format!(
                "default_vcpu = {}: the provider takes 1 or an even number",
                self.default_vcpu
            ));
        }
        if self.sandbox_user.uid == 0 {
            return bad(
                "sandbox_user must not be root: tools would run with every privilege in the sandbox"
                    .into(),
            );
        }
        if let Err(why) = self.check_user(self.sandbox_user) {
            return bad(format!("sandbox_user: {why}"));
        }
        for template in self.images.keys() {
            if template.is_empty() {
                return bad("images: an empty template name".into());
            }
        }
        let api_base = self.api_base()?;
        if let Some(secs) = self.reconnect_budget_secs {
            if !api_base.starts_with("http://") {
                return bad(
                    "reconnect_budget_secs is for tests: it is only accepted with an http:// api_base on loopback (a fake provider)"
                        .into(),
                );
            }
            if secs == 0 {
                return bad("reconnect_budget_secs must not be 0".into());
            }
        }
        self.crabd_source()?;
        self.limits.validate()
    }

    /// How a dropped control connection is opened again: the default, or the same backoff
    /// inside `reconnect_budget_secs`.
    #[must_use]
    pub fn reconnect_policy(&self) -> ReconnectPolicy {
        match self.reconnect_budget_secs {
            Some(secs) => {
                let budget = Duration::from_secs(secs);
                ReconnectPolicy::new(
                    ReconnectPolicy::DEFAULT_INITIAL_BACKOFF,
                    ReconnectPolicy::DEFAULT_MAX_BACKOFF.min(budget),
                    budget,
                )
            }
            None => ReconnectPolicy::default(),
        }
    }

    /// The API base to call, checked.
    pub fn api_base(&self) -> Result<String> {
        check_api_base(self.api_base.as_deref().unwrap_or(DEFAULT_API_BASE))
    }

    /// The delivery mode with its inputs. `crabd_path` and `crabd_sha256` are required with
    /// `upload` and refused without it, so a leftover line cannot look like it is in effect.
    pub fn crabd_source(&self) -> Result<CrabdSource> {
        let bad = |m: &str| Err(VercelError::Config(m.into()));
        match (self.crabd, &self.crabd_path, &self.crabd_sha256) {
            (CrabdDelivery::Image, None, None) => Ok(CrabdSource::Image),
            (CrabdDelivery::Image, _, _) => {
                bad("crabd_path and crabd_sha256 are only read with crabd = \"upload\"")
            }
            (CrabdDelivery::Upload, Some(path), Some(sha256)) => {
                if !path.is_absolute() {
                    return bad("crabd_path must be absolute");
                }
                if sha256.len() != 64
                    || !sha256
                        .bytes()
                        .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
                {
                    return bad("crabd_sha256 must be 64 lowercase hex digits");
                }
                Ok(CrabdSource::Upload {
                    path: path.clone(),
                    sha256: sha256.clone(),
                })
            }
            (CrabdDelivery::Upload, _, _) => {
                bad("crabd = \"upload\" needs crabd_path and crabd_sha256 (the pin of that file)")
            }
        }
    }

    /// The image for a template, or the refusal the design asks for (`TEMPLATE_ERROR`).
    pub fn image(&self, template: &str) -> Result<&TemplateImage> {
        self.images.get(template).ok_or_else(|| {
            VercelError::Config(format!(
                "no image for template `{template}` in [vercel.images]"
            ))
        })
    }

    /// Load the token: from `token_file` when it is set (the environment is then not read),
    /// else from [`TOKEN_ENV`].
    pub fn load_token(&self) -> Result<Token> {
        let env = std::env::var(TOKEN_ENV).ok();
        self.load_token_with(env.as_deref())
    }

    /// [`Self::load_token`] with the environment's value passed in.
    pub fn load_token_with(&self, env: Option<&str>) -> Result<Token> {
        match (&self.token_file, env) {
            (Some(path), _) => read_token_file(path),
            (None, Some(value)) => Token::new(value).map_err(|_| {
                VercelError::Credentials(format!("{TOKEN_ENV} is empty or not a token"))
            }),
            (None, None) => Err(VercelError::Credentials(format!(
                "no token: set token_file (mode 0600) in [vercel], or {TOKEN_ENV}"
            ))),
        }
    }

    /// Validate, load the token, and return what the client needs.
    pub fn client_config(&self) -> Result<ClientConfig> {
        let env = std::env::var(TOKEN_ENV).ok();
        self.client_config_with(env.as_deref())
    }

    /// [`Self::client_config`] with the environment's value passed in.
    pub fn client_config_with(&self, env: Option<&str>) -> Result<ClientConfig> {
        self.validate()?;
        Ok(ClientConfig {
            api_base: self.api_base()?,
            team_id: self.team_id.clone(),
            project_id: self.project_id.clone(),
            token: self.load_token_with(env)?,
            limits: self.limits,
        })
    }
}

/// What [`crate::VercelClient`] is built from.
#[derive(Debug, Clone, PartialEq)]
pub struct ClientConfig {
    /// See [`check_api_base`].
    pub api_base: String,
    pub team_id: String,
    pub project_id: String,
    pub token: Token,
    pub limits: Limits,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    const DIGEST: &str = "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    fn token_file(dir: &Path, content: &str, mode: u32) -> PathBuf {
        let path = dir.join(format!("token-{mode:o}"));
        std::fs::write(&path, content).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
        path
    }

    /// Review L1: neither the config nor a caller makes tools run as the provider's command
    /// user, who has `sudo`, unless the config allows it.
    #[test]
    fn the_command_user_is_refused_unless_allowed() {
        let mut cfg = VercelConfig::new("team_x", "prj_y");
        cfg.crabd = CrabdDelivery::Upload;
        assert_eq!((cfg.command_user(), cfg.allow_command_user), (1000, false));
        cfg.check_user(UserSpec::new(1001, 1001)).unwrap();
        cfg.check_user(UserSpec::new(1234, 1000)).unwrap();
        let why = cfg.check_user(UserSpec::new(1000, 1000)).unwrap_err();
        assert!(
            why.contains("sudo") && why.contains("allow_command_user"),
            "{why}"
        );
        // Another image, another command user.
        cfg.command_user_uid = Some(500);
        cfg.check_user(UserSpec::new(1000, 1000)).unwrap();
        cfg.check_user(UserSpec::new(500, 500)).unwrap_err();
        cfg.allow_command_user = true;
        cfg.check_user(UserSpec::new(500, 500)).unwrap();

        let parsed: VercelConfig = toml::from_str(
            "team_id = \"t\"\nproject_id = \"p\"\ncommand_user_uid = 1500\nallow_command_user = true",
        )
        .unwrap();
        assert_eq!(
            (parsed.command_user(), parsed.allow_command_user),
            (1500, true)
        );
    }

    /// R13, verified 2026-12-03: on an image that sets no `USER` the provider runs commands
    /// as root, and such an image (Sandcrab's templates) has no `sudo`.
    #[test]
    fn the_command_user_follows_the_mode_unless_set() {
        let mut cfg = VercelConfig::new("team_x", "prj_y");
        assert_eq!(cfg.crabd, CrabdDelivery::Image);
        assert_eq!(cfg.command_user(), 0);
        assert!(!cfg.needs_sudo());
        // Root is the command user, so a caller may not ask for root either.
        cfg.check_user(UserSpec::new(1000, 1000)).unwrap();
        cfg.check_user(UserSpec::new(0, 0)).unwrap_err();

        cfg.crabd = CrabdDelivery::Upload;
        assert_eq!(cfg.command_user(), MANAGED_IMAGE_COMMAND_UID);
        assert!(cfg.needs_sudo());

        // A custom image with `USER 1000` and `sudo`: said in the config.
        cfg.crabd = CrabdDelivery::Image;
        cfg.command_user_uid = Some(1000);
        assert!(cfg.needs_sudo());
        cfg.check_user(UserSpec::new(1000, 1000)).unwrap_err();
        // An upload onto an image whose commands run as root.
        cfg.crabd = CrabdDelivery::Upload;
        cfg.command_user_uid = Some(0);
        assert!(!cfg.needs_sudo());

        let parsed: VercelConfig =
            toml::from_str("team_id = \"t\"\nproject_id = \"p\"\ncommand_user_uid = 0").unwrap();
        assert_eq!(
            (parsed.command_user_uid, parsed.command_user()),
            (Some(0), 0)
        );
    }

    #[test]
    fn the_reconnect_budget_is_only_accepted_with_a_fake_provider() {
        let mut cfg = VercelConfig::new("team_abc", "prj_abc");
        assert_eq!(
            cfg.reconnect_policy().budget,
            ReconnectPolicy::DEFAULT_BUDGET
        );
        cfg.reconnect_budget_secs = Some(2);
        // The real provider, and any other https endpoint: refused.
        let e = cfg.validate().unwrap_err().to_string();
        assert!(e.contains("reconnect_budget_secs is for tests"), "{e}");
        cfg.api_base = Some("https://vercel.example".into());
        assert!(cfg.validate().is_err());

        cfg.api_base = Some("http://127.0.0.1:4010".into());
        cfg.validate().unwrap();
        let policy = cfg.reconnect_policy();
        assert_eq!(policy.budget, Duration::from_secs(2));
        assert_eq!(policy.max_backoff, Duration::from_secs(2));
        cfg.reconnect_budget_secs = Some(0);
        assert!(cfg.validate().is_err());

        let cfg: VercelConfig = toml::from_str(
            "team_id = \"t\"\nproject_id = \"p\"\napi_base = \"http://localhost:1\"\nreconnect_budget_secs = 1\n",
        )
        .unwrap();
        cfg.validate().unwrap();
        assert_eq!(cfg.reconnect_budget_secs, Some(1));
    }

    #[test]
    fn parses_the_documented_table() {
        let cfg: VercelConfig = toml::from_str(&format!(
            r#"
            team_id = "team_abc"
            project_id = "prj_abc"
            token_file = "/etc/sandcrab/vercel-token"
            region = "iad1"
            crabd_port = 7070
            max_session_secs = 86400
            default_vcpu = 2

            [images]
            base = "team/sandcrab-base@{DIGEST}"
            "#
        ))
        .unwrap();
        cfg.validate().unwrap();
        assert_eq!(cfg.crabd, CrabdDelivery::Image);
        assert_eq!(cfg.crabd_source().unwrap(), CrabdSource::Image);
        let image = cfg.image("base").unwrap();
        assert_eq!(image.image.repository(), "team/sandcrab-base");
        assert_eq!(image.image.digest(), DIGEST);
        assert_eq!(cfg.api_base().unwrap(), DEFAULT_API_BASE);
        assert!(matches!(cfg.image("python"), Err(VercelError::Config(_))));

        // Only the two ids are required.
        let small: VercelConfig = toml::from_str("team_id = \"t\"\nproject_id = \"p\"").unwrap();
        assert_eq!(small, VercelConfig::new("t", "p"));
        small.validate().unwrap();
    }

    fn map(kv: &[(&str, &str)]) -> BTreeMap<String, String> {
        kv.iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    /// #87: the image's `ENV` is recorded next to its digest, as push-vercel.sh prints it.
    #[test]
    fn an_image_entry_records_the_image_env() {
        let cfg: VercelConfig = toml::from_str(&format!(
            r#"
            team_id = "t"
            project_id = "p"

            [images]
            base = "team/sandcrab-base@{DIGEST}"

            [images.python]
            image = "team/sandcrab-python@{DIGEST}"
            env = [
              "PATH=/usr/local/bin:/usr/bin:/bin",
              "HOME=/home/sandcrab",
              "OPTS=a=b",
            ]

            [images.bare]
            image = "team/sandcrab-bare@{DIGEST}"
            env = []
            "#
        ))
        .unwrap();
        cfg.validate().unwrap();

        let base = cfg.image("base").unwrap();
        assert_eq!(base.image.as_str(), format!("team/sandcrab-base@{DIGEST}"));
        assert_eq!(base.env, None, "the string form records no ENV");

        let python = cfg.image("python").unwrap();
        assert_eq!(python.image.repository(), "team/sandcrab-python");
        assert_eq!(
            python.env.as_deref().unwrap(),
            [
                "PATH=/usr/local/bin:/usr/bin:/bin",
                "HOME=/home/sandcrab",
                "OPTS=a=b"
            ]
        );
        assert_eq!(cfg.image("bare").unwrap().env, Some(Vec::new()));
    }

    #[test]
    fn a_bad_image_entry_is_refused_by_what_is_wrong() {
        let parse = |entry: &str| {
            toml::from_str::<VercelConfig>(&format!(
                "team_id = \"t\"\nproject_id = \"p\"\n[images.base]\n{entry}"
            ))
            .unwrap_err()
            .to_string()
        };
        // A tag is no more a pin in the table form.
        let err = parse("image = \"team/base:latest\"\nenv = []");
        assert!(err.contains("no digest"), "{err}");
        let err = parse("env = [\"HOME=/root\"]");
        assert!(err.contains("missing field `image`"), "{err}");
        let err = parse(&format!("image = \"team/base@{DIGEST}\"\nenvs = []"));
        assert!(err.contains("unknown field `envs`"), "{err}");
        for bad in ["HOME", "=x", "A\\u0000B=1", "A=1\\u0000"] {
            let err = parse(&format!(
                "image = \"team/base@{DIGEST}\"\nenv = [\"A=1\", \"{bad}\"]"
            ));
            assert!(err.contains("NAME=value"), "{bad}: {err}");
        }
        let err = parse(&format!(
            "image = \"team/base@{DIGEST}\"\nenv = \"HOME=/x\""
        ));
        assert!(err.contains("invalid type"), "{err}");
    }

    #[test]
    fn the_image_env_goes_under_the_caller_env() {
        let image = ImageRef::parse(&format!("team/base@{DIGEST}")).unwrap();
        let entry = TemplateImage {
            image: image.clone(),
            env: Some(
                [
                    "HOME=/home/sandcrab",
                    "XDG_CACHE_HOME=/home/sandcrab/.cache",
                    "LANG=C",
                    "LANG=C.UTF-8",
                    "OPTS=a=b",
                ]
                .map(String::from)
                .to_vec(),
            ),
        };
        let caller = map(&[("HOME", "/root"), ("TOKEN", "x")]);
        assert_eq!(
            entry.sandbox_env(&caller),
            map(&[
                ("HOME", "/root"),
                ("LANG", "C.UTF-8"),
                ("OPTS", "a=b"),
                ("TOKEN", "x"),
                ("XDG_CACHE_HOME", "/home/sandcrab/.cache"),
            ])
        );
        // Nothing recorded: the caller's env alone, as before.
        assert_eq!(TemplateImage::from(image).sandbox_env(&caller), caller);
    }

    #[test]
    fn an_inline_token_refuses_the_table() {
        let err = toml::from_str::<VercelConfig>(
            "team_id = \"t\"\nproject_id = \"p\"\ntoken = \"s3cr3t-inline\"",
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("unknown field `token`"), "{err}");
    }

    #[test]
    fn an_image_without_a_digest_is_refused() {
        for bad in [
            "team/base",
            "team/base:latest",
            "team/base@sha256:abc",
            "team/base@md5:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
            "team/base@sha256:0123456789ABCDEF0123456789abcdef0123456789abcdef0123456789abcdef",
            "@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
            "team base@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
        ] {
            assert!(
                matches!(ImageRef::parse(bad), Err(VercelError::Config(_))),
                "{bad}"
            );
        }
        let err = toml::from_str::<VercelConfig>(
            "team_id = \"t\"\nproject_id = \"p\"\n[images]\nbase = \"team/base:latest\"",
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("no digest"), "{err}");

        let image = ImageRef::parse(&format!("registry.example:5000/team/base@{DIGEST}")).unwrap();
        assert_eq!(image.repository(), "registry.example:5000/team/base");
        assert!(image.matches_reported(&format!("other/name@{DIGEST}")));
        assert!(!image.matches_reported("team/base:latest"));
        assert!(!image.matches_reported(&format!("team/base@{}", DIGEST.replace('0', "1"))));
    }

    #[test]
    fn a_token_file_open_to_group_or_others_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        for mode in [0o640, 0o604, 0o660, 0o644, 0o620, 0o602] {
            let path = token_file(dir.path(), "tok_s3cr3t\n", mode);
            match read_token_file(&path) {
                Err(VercelError::Credentials(m)) => {
                    assert!(m.contains("0600"), "{m}");
                    assert!(!m.contains("s3cr3t"), "{m}");
                }
                other => panic!("{mode:o}: {other:?}"),
            }
        }
        for mode in [0o600, 0o400] {
            let path = token_file(dir.path(), "  tok_s3cr3t\n", mode);
            assert_eq!(read_token_file(&path).unwrap().expose(), "tok_s3cr3t");
        }
    }

    #[test]
    fn a_token_file_that_is_no_token_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("nope");
        assert!(matches!(
            read_token_file(&missing),
            Err(VercelError::Credentials(_))
        ));
        assert!(matches!(
            read_token_file(dir.path()),
            Err(VercelError::Credentials(_))
        ));
        let empty = token_file(dir.path(), "\n", 0o600);
        assert!(matches!(
            read_token_file(&empty),
            Err(VercelError::Credentials(_))
        ));
        let dir2 = tempfile::tempdir().unwrap();
        let two_lines = token_file(dir2.path(), "tok_a\ntok_b\n", 0o600);
        let err = read_token_file(&two_lines).unwrap_err().to_string();
        assert!(!err.contains("tok_a"), "{err}");
        let dir3 = tempfile::tempdir().unwrap();
        let big = token_file(dir3.path(), &"a".repeat(9000), 0o600);
        assert!(
            read_token_file(&big)
                .unwrap_err()
                .to_string()
                .contains("too large")
        );
    }

    #[test]
    fn the_token_comes_from_the_file_or_else_the_environment() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = VercelConfig::new("t", "p");
        assert!(matches!(
            cfg.load_token_with(None),
            Err(VercelError::Credentials(_))
        ));
        assert_eq!(
            cfg.load_token_with(Some("tok_env\n")).unwrap().expose(),
            "tok_env"
        );
        assert!(matches!(
            cfg.load_token_with(Some("  ")),
            Err(VercelError::Credentials(_))
        ));
        let err = cfg
            .load_token_with(Some("tok with space"))
            .unwrap_err()
            .to_string();
        assert!(!err.contains("tok with"), "{err}");

        // A named file is the source; a bad file is not papered over by the environment.
        cfg.token_file = Some(token_file(dir.path(), "tok_file", 0o600));
        assert_eq!(
            cfg.load_token_with(Some("tok_env")).unwrap().expose(),
            "tok_file"
        );
        cfg.token_file = Some(token_file(dir.path(), "tok_file", 0o644));
        assert!(cfg.load_token_with(Some("tok_env")).is_err());
    }

    #[test]
    fn upload_mode_is_explicit_and_complete() {
        let mut cfg = VercelConfig::new("t", "p");
        cfg.crabd_path = Some("/opt/crabd".into());
        assert!(cfg.validate().is_err(), "a path without upload mode");
        cfg.crabd = CrabdDelivery::Upload;
        assert!(cfg.validate().is_err(), "upload without the pin");
        cfg.crabd_sha256 = Some("xyz".into());
        assert!(cfg.validate().is_err(), "a pin that is no digest");
        cfg.crabd_sha256 = Some(DIGEST.trim_start_matches("sha256:").into());
        assert!(matches!(
            cfg.crabd_source().unwrap(),
            CrabdSource::Upload { .. }
        ));
        cfg.crabd_path = Some("relative/crabd".into());
        assert!(cfg.validate().is_err());

        let parsed: VercelConfig =
            toml::from_str("team_id = \"t\"\nproject_id = \"p\"\ncrabd = \"upload\"").unwrap();
        assert_eq!(parsed.crabd, CrabdDelivery::Upload);
        assert!(
            toml::from_str::<VercelConfig>("team_id = \"t\"\nproject_id = \"p\"\ncrabd = \"auto\"")
                .is_err()
        );
    }

    #[test]
    fn validation_refuses_what_the_provider_would() {
        let ok = VercelConfig::new("team_x", "prj_x");
        ok.validate().unwrap();
        type Change = Box<dyn Fn(&mut VercelConfig)>;
        let cases: Vec<(&str, Change)> = vec![
            ("team", Box::new(|c| c.team_id.clear())),
            ("project", Box::new(|c| c.project_id = "a b".into())),
            ("region", Box::new(|c| c.region.clear())),
            ("port", Box::new(|c| c.crabd_port = 0)),
            ("session", Box::new(|c| c.max_session_secs = 0)),
            ("vcpu 3", Box::new(|c| c.default_vcpu = 3)),
            ("vcpu 0", Box::new(|c| c.default_vcpu = 0)),
            ("root", Box::new(|c| c.sandbox_user = UserSpec::new(0, 0))),
            (
                "command user",
                Box::new(|c| {
                    c.command_user_uid = Some(1000);
                    c.sandbox_user = UserSpec::new(1000, 1000);
                }),
            ),
            (
                "moved command user",
                Box::new(|c| c.command_user_uid = Some(c.sandbox_user.uid)),
            ),
            ("limits", Box::new(|c| c.limits.create_burst = 0)),
            (
                "base",
                Box::new(|c| c.api_base = Some("http://api.example.com".into())),
            ),
        ];
        for (name, change) in cases {
            let mut cfg = ok.clone();
            change(&mut cfg);
            assert!(
                matches!(cfg.validate(), Err(VercelError::Config(_))),
                "{name}"
            );
        }
        assert!(valid_vcpus(1) && valid_vcpus(2) && valid_vcpus(8));
        assert!(!valid_vcpus(0) && !valid_vcpus(3) && !valid_vcpus(7));
    }

    #[test]
    fn plain_http_is_for_loopback_only() {
        for ok in [
            "https://api.vercel.com",
            "https://api.vercel.com/",
            "http://127.0.0.1:8080",
            "http://localhost:1",
            "http://[::1]:9000",
        ] {
            assert!(check_api_base(ok).is_ok(), "{ok}");
        }
        assert_eq!(
            check_api_base("https://api.vercel.com/").unwrap(),
            DEFAULT_API_BASE
        );
        for bad in [
            "api.vercel.com",
            "ftp://api.vercel.com",
            "http://api.vercel.com",
            "http://10.0.0.1:80",
            "http://127.0.0.1.example.com",
            "https://api.vercel.com/v2",
            "https://user@api.vercel.com",
            "https://",
            "https://api.vercel.com?x=1",
        ] {
            assert!(check_api_base(bad).is_err(), "{bad}");
        }
    }
}
