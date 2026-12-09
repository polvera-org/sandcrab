//! `--backend vercel`: the config file with the `[vercel]` table, and the `doctor` checks.
//!
//! The backend is only ever the one named with `--backend`. The provider token is never a
//! flag and never in the config file: it comes from `token_file` (mode `0600`) or
//! `SANDCRAB_VERCEL_TOKEN`. `doctor` makes one list call to the provider, and only when a
//! config and a token are there; it never creates a sandbox.

use std::path::{Path, PathBuf};

use anyhow::Context;
use sandcrab_sdk::VercelConfig;
use sandcrab_sdk::vercel::api::ListQuery;
use sandcrab_sdk::vercel::backend::IMAGE_CRABD;
use sandcrab_sdk::vercel::config::TOKEN_ENV;
use sandcrab_sdk::vercel::reap::NAME_PREFIX;
use sandcrab_sdk::vercel::{
    CrabdDelivery, CrabdSource, ErrorKind, TIMEOUT_MARGIN, VercelClient, VercelError,
};
use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::Global;
use crate::args::BackendArg;
use crate::doctor::{Report, Status};
use crate::util;

/// The config file in the state root, read when `--vercel-config` is not given.
pub const CONFIG_FILE: &str = "vercel.toml";

/// The file: only its `[vercel]` table is read (and in it, unknown fields are refused), so a
/// `sandcrab server` config that carries the table can be passed as is.
#[derive(Debug, Deserialize)]
struct ConfigFile {
    vercel: Option<VercelConfig>,
}

/// `--vercel-config` (or `$SANDCRAB_VERCEL_CONFIG`), else `<state root>/vercel.toml`; and
/// whether it was given.
pub fn config_path(g: &Global) -> anyhow::Result<(PathBuf, bool)> {
    match &g.vercel_config {
        Some(path) => Ok((path.clone(), true)),
        None => Ok((util::state_root(g)?.join(CONFIG_FILE), false)),
    }
}

/// Parse and validate the `[vercel]` table of `path`. Does not load the token.
pub fn load(path: &Path) -> anyhow::Result<VercelConfig> {
    let raw = std::fs::read_to_string(path).with_context(|| {
        format!(
            "the vercel backend needs a config file with a [vercel] table: cannot read {} \
             (pass --vercel-config FILE or set SANDCRAB_VERCEL_CONFIG)",
            path.display()
        )
    })?;
    let file: ConfigFile =
        toml::from_str(&raw).with_context(|| format!("vercel config {}", path.display()))?;
    let config = file
        .vercel
        .with_context(|| format!("vercel config {}: no [vercel] table", path.display()))?;
    config
        .validate()
        .with_context(|| format!("vercel config {}", path.display()))?;
    Ok(config)
}

/// The config for `--backend vercel`, and the file it came from.
pub fn config(g: &Global) -> anyhow::Result<(VercelConfig, PathBuf)> {
    let (path, _) = config_path(g)?;
    Ok((load(&path)?, path))
}

/// One `doctor` line: check name, status, detail.
pub type Line = (String, Status, String);

fn line(name: impl Into<String>, status: Status, detail: impl Into<String>) -> Line {
    (name.into(), status, detail.into())
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// How `crabd` gets into a sandbox, and in upload mode whether the file matches its pin.
fn crabd(config: &VercelConfig, bad: Status) -> Line {
    const NAME: &str = "vercel:crabd";
    match config.crabd_source() {
        Err(e) => line(NAME, bad, e.to_string()),
        Ok(CrabdSource::Image) => line(
            NAME,
            Status::Ok,
            format!(
                "image mode: every image of [vercel.images] must carry crabd from this build \
                 at {IMAGE_CRABD} (templates/push-vercel.sh); its version is checked at spawn"
            ),
        ),
        Ok(CrabdSource::Upload { path, sha256 }) => match std::fs::read(&path) {
            Err(e) => line(NAME, bad, format!("crabd_path {}: {e}", path.display())),
            Ok(bytes) => {
                let actual = sha256_hex(&bytes);
                if actual == sha256 {
                    line(
                        NAME,
                        Status::Ok,
                        format!(
                            "upload mode: {} matches crabd_sha256 (uploaded into every sandbox; \
                             it must be a static linux/amd64 build)",
                            path.display()
                        ),
                    )
                } else {
                    // A file that is there but is not the pinned one is never uploaded.
                    line(
                        NAME,
                        Status::Fail,
                        format!(
                            "crabd_path {} is sha256:{actual}, crabd_sha256 pins sha256:{sha256}: \
                             spawns are refused",
                            path.display()
                        ),
                    )
                }
            }
        },
    }
}

/// The token (loaded, then one list call to the provider) and the project that call names.
async fn token_and_project(
    config: &VercelConfig,
    env_token: Option<&str>,
    bad: Status,
) -> [Line; 2] {
    const TOKEN: &str = "vercel:token";
    const PROJECT: &str = "vercel:project";
    let skipped = |why: &str| line(PROJECT, Status::Info, format!("not checked ({why})"));
    let source = match &config.token_file {
        Some(path) => format!("token_file {}", path.display()),
        None => TOKEN_ENV.to_owned(),
    };
    let client = match config
        .client_config_with(env_token)
        .and_then(VercelClient::new)
    {
        Ok(client) => client,
        Err(e @ VercelError::Credentials(_)) => {
            return [
                line(TOKEN, bad, format!("missing or unusable token: {e}")),
                skipped("needs the token"),
            ];
        }
        Err(e) => {
            return [line(TOKEN, bad, e.to_string()), skipped("needs the token")];
        }
    };
    // The cheapest call that needs the token, the team and the project: one sandbox of ours.
    let query = ListQuery {
        name_prefix: Some(format!("{NAME_PREFIX}-")),
        tag: None,
        limit: Some(1),
    };
    let scope = format!("team `{}`, project `{}`", config.team_id, config.project_id);
    match client.list_page(&query, None).await {
        Ok(_) => [
            line(
                TOKEN,
                Status::Ok,
                format!("{source}: accepted by the provider"),
            ),
            line(
                PROJECT,
                Status::Ok,
                format!("{scope}: the provider listed its sandboxes"),
            ),
        ],
        Err(e) => match e.kind() {
            Some(ErrorKind::Credentials) => [
                line(
                    TOKEN,
                    bad,
                    format!("{source}: the provider rejected the token: {e}"),
                ),
                skipped("needs a valid token"),
            ],
            Some(ErrorKind::Forbidden | ErrorKind::NotFound | ErrorKind::Refused) => [
                line(
                    TOKEN,
                    Status::Ok,
                    format!("{source}: accepted by the provider"),
                ),
                line(
                    PROJECT,
                    bad,
                    format!("{scope}: the provider refused to list its sandboxes: {e}"),
                ),
            ],
            _ => [
                line(TOKEN, bad, format!("{source}: could not be checked: {e}")),
                skipped("the provider was not reached"),
            ],
        },
    }
}

/// One line per template: the image `[vercel.images]` gives it, or that it has none.
fn images(config: &VercelConfig, templates: &[String], bad: Status) -> Vec<Line> {
    let mut out = Vec::new();
    if config.images.is_empty() {
        out.push(line(
            "vercel:images",
            bad,
            "[vercel.images] is empty: no template has an image, every spawn is refused",
        ));
    }
    for template in templates {
        let name = format!("vercel:image:{template}");
        match config.images.get(template) {
            Some(entry) if entry.env.is_none() && config.crabd == CrabdDelivery::Image => {
                out.push(line(
                    name,
                    Status::Warn,
                    format!(
                        "{} has no `env` recorded: commands run without the image's ENV, with \
                         HOME in the working directory (a synced mount). Push it again with \
                         templates/push-vercel.sh and use the entry it prints",
                        entry.image
                    ),
                ));
            }
            Some(entry) if entry.env.is_none() => {
                out.push(line(
                    name,
                    Status::Warn,
                    format!(
                        "{} has no `env`: in upload mode the image's ENV is not read, so HOME is \
                         the working directory (a synced mount). Give the entry an `env` list \
                         with a HOME outside it (docs/cloud-vercel.md, Config)",
                        entry.image
                    ),
                ));
            }
            Some(entry) => out.push(line(
                name,
                Status::Ok,
                format!(
                    "{} (pinned by digest; whether the provider has it is first seen at a \
                     spawn, doctor creates no sandbox)",
                    entry.image
                ),
            )),
            None => out.push(line(
                name,
                Status::Warn,
                format!(
                    "template `{template}` has no image in [vercel.images]: spawns from it are \
                     refused"
                ),
            )),
        }
    }
    for template in config.images.keys() {
        if !templates.contains(template) {
            out.push(line(
                format!("vercel:image:{template}"),
                Status::Warn,
                format!("[vercel.images] names `{template}`, which is not a template in the template directories"),
            ));
        }
    }
    out
}

/// Every check of a loaded config. `bad` is the status of a blocker (a failure when the
/// backend is selected, a warning otherwise); `env_token` is `$SANDCRAB_VERCEL_TOKEN`.
pub async fn checks(
    config: &VercelConfig,
    templates: &[String],
    env_token: Option<&str>,
    bad: Status,
) -> Vec<Line> {
    let mut out = vec![crabd(config, bad)];
    out.extend(token_and_project(config, env_token, bad).await);
    out.extend(images(config, templates, bad));
    let max_ttl = config
        .max_session_secs
        .saturating_sub(TIMEOUT_MARGIN.as_secs());
    out.push(line(
        "vercel:session",
        Status::Info,
        format!(
            "max_session_secs = {}: a sandbox needs a TTL, of at most {max_ttl} s; region {}",
            config.max_session_secs, config.region
        ),
    ));
    out
}

pub async fn doctor(g: &Global, r: &mut Report) {
    let selected = matches!(g.backend, Some(BackendArg::Vercel));
    let bad = if selected { Status::Fail } else { Status::Warn };
    let (path, given) = match config_path(g) {
        Ok(p) => p,
        Err(e) => return r.add("vercel", bad, e.to_string()),
    };
    if !selected && !given && !path.exists() {
        return r.add(
            "vercel",
            Status::Info,
            format!(
                "vercel: not configured (no {}; --vercel-config FILE with a [vercel] table \
                 sets it up)",
                path.display()
            ),
        );
    }
    let config = match load(&path) {
        Ok(c) => c,
        Err(e) => {
            r.add("vercel:config", bad, format!("{e:#}"));
            return r.add("vercel", bad, "vercel: unavailable (config)");
        }
    };
    r.add(
        "vercel:config",
        Status::Ok,
        format!("{} parses", path.display()),
    );
    let templates: Vec<String> = util::templates(g)
        .map(|t| t.list().iter().map(|t| t.name().to_owned()).collect())
        .unwrap_or_default();
    let env_token = std::env::var(TOKEN_ENV).ok();
    let lines = checks(&config, &templates, env_token.as_deref(), bad).await;
    // What stops a spawn of any template. A template without an image stops only its own
    // spawns.
    let blockers: Vec<&str> = lines
        .iter()
        .filter(|(name, status, _)| {
            !name.starts_with("vercel:image:") && (*status == Status::Fail || *status == bad)
        })
        .map(|(name, _, _)| name.strip_prefix("vercel:").unwrap_or(name))
        .collect();
    let summary = if blockers.is_empty() {
        (
            Status::Ok,
            "vercel: ready (one provider microVM per sandbox; mounts are synced, not live)"
                .to_owned(),
        )
    } else {
        (
            bad,
            format!("vercel: unavailable ({})", blockers.join(", ")),
        )
    };
    for (name, status, detail) in lines {
        r.add(name, status, detail);
    }
    r.add("vercel", summary.0, summary.1);
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use sandcrab_backend_vercel::api::Op;
    use sandcrab_backend_vercel::testing::FakeProvider;

    use super::*;

    const IMAGE: &str = "team/sandcrab-base@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    fn find<'a>(lines: &'a [Line], name: &str) -> &'a Line {
        lines
            .iter()
            .find(|(n, _, _)| n == name)
            .unwrap_or_else(|| panic!("no check `{name}` in {lines:?}"))
    }

    /// A config file for the fake provider, in upload mode, with an image for `base`.
    fn write_config(dir: &Path, fake: &FakeProvider, extra: &str) -> PathBuf {
        let crabd = dir.join("crabd");
        std::fs::write(&crabd, b"stand-in for a static crabd\n").unwrap();
        let token = dir.join("token");
        std::fs::write(&token, FakeProvider::TOKEN).unwrap();
        std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o600)).unwrap();
        let path = dir.join("vercel.toml");
        std::fs::write(
            &path,
            format!(
                "backend = \"vercel\"\n\n[vercel]\nteam_id = \"{}\"\nproject_id = \"{}\"\n\
                 token_file = \"{}\"\napi_base = \"{}\"\ncrabd = \"upload\"\n\
                 crabd_path = \"{}\"\ncrabd_sha256 = \"{}\"\n{extra}\n\
                 [vercel.images]\nbase = \"{IMAGE}\"\n\n[sync]\nmax_concurrent = 8\n",
                FakeProvider::TEAM_ID,
                FakeProvider::PROJECT_ID,
                token.display(),
                fake.base_url(),
                crabd.display(),
                sha256_hex(&std::fs::read(&crabd).unwrap()),
            ),
        )
        .unwrap();
        path
    }

    fn templates() -> Vec<String> {
        vec!["base".to_owned(), "noimage".to_owned()]
    }

    #[tokio::test]
    async fn the_table_is_read_from_a_file_that_may_hold_other_tables() {
        let tmp = tempfile::tempdir().unwrap();
        let fake = FakeProvider::start().await;
        let path = write_config(tmp.path(), &fake, "max_session_secs = 2700");
        let config = load(&path).unwrap();
        assert_eq!(config.team_id, FakeProvider::TEAM_ID);
        assert_eq!(config.max_session_secs, 2700);
        assert_eq!(config.images["base"].image.as_str(), IMAGE);

        // An unknown field in the table is refused, by name.
        let path = write_config(tmp.path(), &fake, "tokne_file = \"/x\"");
        let err = format!("{:#}", load(&path).unwrap_err());
        assert!(err.contains("tokne_file"), "{err}");

        // A tag is not a pin.
        std::fs::write(
            &path,
            "[vercel]\nteam_id = \"t\"\nproject_id = \"p\"\n[vercel.images]\nbase = \"repo:latest\"\n",
        )
        .unwrap();
        let err = format!("{:#}", load(&path).unwrap_err());
        assert!(err.contains("no digest"), "{err}");

        // No table, and no file: both say what is missing.
        std::fs::write(&path, "backend = \"vercel\"\n").unwrap();
        let err = format!("{:#}", load(&path).unwrap_err());
        assert!(err.contains("no [vercel] table"), "{err}");
        let err = format!("{:#}", load(&tmp.path().join("absent.toml")).unwrap_err());
        assert!(
            err.contains("absent.toml") && err.contains("--vercel-config"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn a_good_setup_passes_with_one_list_call_and_no_sandbox() {
        let tmp = tempfile::tempdir().unwrap();
        let fake = FakeProvider::start().await;
        let mut config = load(&write_config(tmp.path(), &fake, "")).unwrap();
        config.images.get_mut("base").unwrap().env = Some(vec!["HOME=/home/dev".into()]);
        let lines = checks(&config, &["base".to_owned()], None, Status::Fail).await;
        for name in [
            "vercel:crabd",
            "vercel:token",
            "vercel:project",
            "vercel:image:base",
        ] {
            let (_, status, detail) = find(&lines, name);
            assert_eq!(*status, Status::Ok, "{name}: {detail}");
        }
        assert!(find(&lines, "vercel:image:base").2.contains(IMAGE));
        assert!(find(&lines, "vercel:project").2.contains("prj_fake"));
        assert!(
            lines.iter().all(|(_, s, _)| *s != Status::Fail),
            "{lines:?}"
        );
        assert_eq!(fake.requests().len(), 1);
        assert_eq!(fake.count(Op::List), 1);
        // The token is in no line.
        assert!(
            lines
                .iter()
                .all(|(_, _, d)| !d.contains(FakeProvider::TOKEN)),
            "{lines:?}"
        );
    }

    #[tokio::test]
    async fn a_missing_token_and_a_missing_image_are_reported_by_name() {
        let tmp = tempfile::tempdir().unwrap();
        let fake = FakeProvider::start().await;
        let mut config = load(&write_config(tmp.path(), &fake, "")).unwrap();
        config.images.get_mut("base").unwrap().env = Some(vec!["HOME=/home/dev".into()]);

        // No token file and nothing in the environment.
        config.token_file = None;
        let lines = checks(&config, &templates(), None, Status::Fail).await;
        let (_, status, detail) = find(&lines, "vercel:token");
        assert_eq!(*status, Status::Fail);
        assert!(
            detail.contains("token_file") && detail.contains(TOKEN_ENV),
            "{detail}"
        );
        assert_eq!(find(&lines, "vercel:project").1, Status::Info);
        assert!(
            fake.requests().is_empty(),
            "nothing is sent without a token"
        );

        // The template without an image is named; the one with an image passes.
        let (_, status, detail) = find(&lines, "vercel:image:noimage");
        assert_eq!(*status, Status::Warn);
        assert!(detail.contains("`noimage`"), "{detail}");
        assert_eq!(find(&lines, "vercel:image:base").1, Status::Ok);

        // A token file that others can read is not a token.
        let loose = tmp.path().join("loose-token");
        std::fs::write(&loose, FakeProvider::TOKEN).unwrap();
        std::fs::set_permissions(&loose, std::fs::Permissions::from_mode(0o644)).unwrap();
        config.token_file = Some(loose);
        let lines = checks(&config, &templates(), None, Status::Fail).await;
        assert_eq!(find(&lines, "vercel:token").1, Status::Fail);
        assert!(fake.requests().is_empty());

        // No image at all blocks the backend; an image for no template is pointed out.
        config.images.clear();
        let lines = checks(&config, &templates(), None, Status::Fail).await;
        assert_eq!(find(&lines, "vercel:images").1, Status::Fail);
        let config = load(&write_config(tmp.path(), &fake, "")).unwrap();
        let lines = checks(&config, &["other".to_owned()], None, Status::Warn).await;
        let (_, status, detail) = find(&lines, "vercel:image:base");
        assert_eq!(*status, Status::Warn);
        assert!(detail.contains("not a template"), "{detail}");
    }

    /// #87: in image mode an entry without the image's ENV is a warning that says how to
    /// record it; with it the line passes.
    #[tokio::test]
    async fn an_image_without_its_env_recorded_is_a_warning_in_image_mode() {
        let tmp = tempfile::tempdir().unwrap();
        let fake = FakeProvider::start().await;
        let mut config = load(&write_config(tmp.path(), &fake, "")).unwrap();
        let base = || ["base".to_owned()];

        assert_eq!(config.images["base"].env, None);
        config.crabd = CrabdDelivery::Image;
        config.crabd_path = None;
        config.crabd_sha256 = None;
        let lines = checks(&config, &base(), None, Status::Fail).await;
        let (_, status, detail) = find(&lines, "vercel:image:base");
        assert_eq!(*status, Status::Warn);
        assert!(
            detail.contains(IMAGE) && detail.contains("env") && detail.contains("push-vercel.sh"),
            "{detail}"
        );

        config.images.get_mut("base").unwrap().env = Some(vec!["HOME=/home/sandcrab".into()]);
        let lines = checks(&config, &base(), None, Status::Fail).await;
        let (_, status, detail) = find(&lines, "vercel:image:base");
        assert_eq!(*status, Status::Ok, "{detail}");
        assert!(detail.contains(IMAGE), "{detail}");
    }

    /// #87: in upload mode the managed image's ENV is read from nowhere, so an entry without
    /// `env` leaves HOME in the working directory: a warning that points to the `env` list.
    #[tokio::test]
    async fn an_entry_without_env_is_a_warning_in_upload_mode() {
        let tmp = tempfile::tempdir().unwrap();
        let fake = FakeProvider::start().await;
        let mut config = load(&write_config(tmp.path(), &fake, "")).unwrap();
        let base = || ["base".to_owned()];
        assert_eq!(config.crabd, CrabdDelivery::Upload);
        assert_eq!(config.images["base"].env, None);

        let lines = checks(&config, &base(), None, Status::Fail).await;
        let (_, status, detail) = find(&lines, "vercel:image:base");
        assert_eq!(*status, Status::Warn, "{detail}");
        assert!(
            detail.contains(IMAGE)
                && detail.contains("`env`")
                && detail.contains("HOME")
                && detail.contains("docs/cloud-vercel.md"),
            "{detail}"
        );
        assert!(!detail.contains("push-vercel.sh"), "{detail}");

        config.images.get_mut("base").unwrap().env = Some(vec!["HOME=/home/dev".into()]);
        let lines = checks(&config, &base(), None, Status::Fail).await;
        let (_, status, detail) = find(&lines, "vercel:image:base");
        assert_eq!(*status, Status::Ok, "{detail}");
    }

    #[tokio::test]
    async fn a_rejected_token_a_wrong_team_and_an_unpinned_crabd_fail() {
        let tmp = tempfile::tempdir().unwrap();
        let fake = FakeProvider::start().await;
        let mut config = load(&write_config(tmp.path(), &fake, "")).unwrap();

        // From the environment, and wrong: the provider's refusal, without the token.
        config.token_file = None;
        let wrong = "not-the-token-0123456789abcdef";
        let lines = checks(&config, &templates(), Some(wrong), Status::Fail).await;
        let (_, status, detail) = find(&lines, "vercel:token");
        assert_eq!(*status, Status::Fail);
        assert!(detail.contains("rejected the token"), "{detail}");
        assert!(!detail.contains(wrong), "{detail}");
        assert_eq!(find(&lines, "vercel:project").1, Status::Info);

        // The right token for another team: the token is fine, the scope is not.
        config.team_id = "team_other".into();
        let lines = checks(
            &config,
            &templates(),
            Some(FakeProvider::TOKEN),
            Status::Fail,
        )
        .await;
        assert_eq!(find(&lines, "vercel:token").1, Status::Ok);
        let (_, status, detail) = find(&lines, "vercel:project");
        assert_eq!(*status, Status::Fail);
        assert!(detail.contains("team_other"), "{detail}");

        // A `crabd` that is not the pinned one fails even when the backend is not selected.
        let config = load(&write_config(tmp.path(), &fake, "")).unwrap();
        std::fs::write(tmp.path().join("crabd"), b"something else\n").unwrap();
        let lines = checks(&config, &templates(), None, Status::Warn).await;
        let (_, status, detail) = find(&lines, "vercel:crabd");
        assert_eq!(*status, Status::Fail);
        assert!(detail.contains("crabd_sha256"), "{detail}");
        // And a missing file is a blocker.
        std::fs::remove_file(tmp.path().join("crabd")).unwrap();
        let lines = checks(&config, &templates(), None, Status::Warn).await;
        assert_eq!(find(&lines, "vercel:crabd").1, Status::Warn);
    }
}
