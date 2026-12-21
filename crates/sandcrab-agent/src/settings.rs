//! Saved settings of the `crab` command line: the default backend, provider and model
//! (`<state root>/agent/settings.json`) and the keys `/login` saved
//! (`<state root>/agent/credentials.json`, mode 0600).
//!
//! Both files are used after the flags and the variables, never before them, and only by
//! the command line: `crab acp` takes everything from its host's environment. Each
//! file is replaced whole (written next to it, then renamed), so a reader never sees half
//! of one.
//!
//! A credentials file that another user can read is refused, as `ssh` refuses such a key.
//! An OS keychain is a later step.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use serde::{Deserialize, Serialize};

use crate::llm::provider::{self, ProviderArg, Saved, Secret};

/// The file of the defaults.
pub const SETTINGS_FILE: &str = "settings.json";
/// The file of the saved keys.
pub const CREDENTIALS_FILE: &str = "credentials.json";

/// The defaults. Every field is optional; an unknown one is ignored (and dropped when the
/// file is next written).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Settings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_owned: Option<Vec<String>>,
    /// The default `--backend`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend: Option<String>,
    /// The default `--provider`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    /// The default `--model` of each provider (`/model`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub models: BTreeMap<String, String>,
}

/// Move the entry of the retired provider name to its new one, unless the new one has an
/// entry of its own (that one wins). `true` when there was an entry to move.
fn rename_legacy<V>(map: &mut BTreeMap<String, V>) -> bool {
    use crate::llm::opencode_go::{LEGACY_NAME, NAME};
    match map.remove(LEGACY_NAME) {
        Some(v) => {
            map.entry(NAME.to_owned()).or_insert(v);
            true
        }
        None => false,
    }
}

impl Settings {
    /// Read a file's `opencode` as `opencode-go` (the Console preset became Go): the
    /// default provider and the default model. The file itself is rewritten with the new
    /// name the next time it is saved. One notice per process, from the first read.
    fn migrate_legacy(&mut self) {
        use crate::llm::opencode_go::{LEGACY_NAME, NAME, legacy_notice};
        let mut moved = rename_legacy(&mut self.models);
        if self.provider.as_deref() == Some(LEGACY_NAME) {
            self.provider = Some(NAME.to_owned());
            moved = true;
        }
        if moved {
            legacy_notice();
        }
    }
}

/// The saved keys, by provider name. `Debug` names the providers only.
#[derive(Default, Clone, Serialize, Deserialize)]
struct Credentials {
    #[serde(default)]
    keys: BTreeMap<String, String>,
}

impl std::fmt::Debug for Credentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Credentials")
            .field("providers", &self.keys.keys().collect::<Vec<_>>())
            .finish()
    }
}

/// The two files under one state root.
#[derive(Debug, Clone)]
pub struct SettingsStore {
    dir: PathBuf,
}

impl SettingsStore {
    /// `<state_root>/agent`.
    #[must_use]
    pub fn new(state_root: &Path) -> Self {
        Self {
            dir: state_root.join("agent"),
        }
    }

    #[must_use]
    pub fn settings_path(&self) -> PathBuf {
        self.dir.join(SETTINGS_FILE)
    }

    #[must_use]
    pub fn credentials_path(&self) -> PathBuf {
        self.dir.join(CREDENTIALS_FILE)
    }

    /// The agent's state directory (`<state root>/agent`).
    #[must_use]
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The Sign in with ChatGPT tokens (`crate::llm::siwc`).
    #[must_use]
    pub fn chatgpt_path(&self) -> PathBuf {
        crate::llm::siwc::file_in(&self.dir)
    }

    /// The defaults; none saved yet: all unset. A saved `host_owned` that does not parse
    /// is an error naming the file and the command that removes it.
    pub fn load(&self) -> anyhow::Result<Settings> {
        let settings = self.read_settings()?;
        crate::host_mode::HostOwned::parse_startup_names(settings.host_owned.iter().flatten())
            .with_context(|| {
                format!(
                    "host_owned in {} (`crab config unset host-owned` removes it)",
                    self.settings_path().display()
                )
            })?;
        Ok(settings)
    }

    /// Change the defaults and save them; returns what was saved. The file is read as it
    /// is, without [`Self::load`]'s checks, so `config set` and `config unset` can repair a
    /// value that `load` refuses.
    pub fn update(&self, change: impl FnOnce(&mut Settings)) -> anyhow::Result<Settings> {
        let mut s = self.read_settings()?;
        change(&mut s);
        write_json(&self.settings_path(), &s)?;
        Ok(s)
    }

    /// The defaults file as it is, with the retired provider name read as its new one.
    fn read_settings(&self) -> anyhow::Result<Settings> {
        let mut s: Settings = read_json(&self.settings_path())?;
        s.migrate_legacy();
        Ok(s)
    }

    fn credentials(&self) -> anyhow::Result<Credentials> {
        let path = self.credentials_path();
        check_private(&path)?;
        let mut c: Credentials = read_json(&path)?;
        // A key saved under `opencode` is the same key, now `opencode-go`'s; it is written
        // under the new name the next time a key is saved or removed.
        if rename_legacy(&mut c.keys) {
            crate::llm::opencode_go::legacy_notice();
        }
        Ok(c)
    }

    /// The providers a key is saved for, by name.
    pub fn saved_key_providers(&self) -> anyhow::Result<Vec<String>> {
        Ok(self.credentials()?.keys.into_keys().collect())
    }

    /// Save `key` for `provider`, replacing an earlier one.
    pub fn set_key(&self, provider: ProviderArg, key: &Secret) -> anyhow::Result<()> {
        let mut c = self.credentials()?;
        c.keys
            .insert(provider.name().to_owned(), key.expose().to_owned());
        write_json(&self.credentials_path(), &c)
    }

    /// Remove the key of `provider`; `false` when none was saved.
    pub fn remove_key(&self, provider: ProviderArg) -> anyhow::Result<bool> {
        let mut c = self.credentials()?;
        if c.keys.remove(provider.name()).is_none() {
            return Ok(false);
        }
        write_json(&self.credentials_path(), &c)?;
        Ok(true)
    }

    /// Everything saved, in the form [`provider::resolve`] takes. A provider name the
    /// files hold that this build does not know is an error naming the file.
    pub fn saved(&self) -> anyhow::Result<Saved> {
        let s = self.load()?;
        let c = self.credentials()?;
        let parse = |name: &str, file: &Path| {
            provider::parse_provider(name).map_err(|e| anyhow::anyhow!("{}: {e}", file.display()))
        };
        let (sp, cp) = (self.settings_path(), self.credentials_path());
        let mut out = Saved {
            provider: s.provider.as_deref().map(|p| parse(p, &sp)).transpose()?,
            ..Saved::default()
        };
        for (p, m) in &s.models {
            out.models.push((parse(p, &sp)?, m.clone()));
        }
        for (p, k) in &c.keys {
            if !k.trim().is_empty() {
                out.keys.push((parse(p, &cp)?, Secret::new(k.clone())));
            }
        }
        Ok(out)
    }
}

fn read_json<T: Default + serde::de::DeserializeOwned>(path: &Path) -> anyhow::Result<T> {
    match std::fs::read(path) {
        Ok(bytes) => {
            serde_json::from_slice(&bytes).with_context(|| format!("parsing {}", path.display()))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(T::default()),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

/// Write `value` to a file next to `path` (mode 0600, in a 0700 directory), then rename it
/// over `path`.
fn write_json<T: Serialize>(path: &Path, value: &T) -> anyhow::Result<()> {
    use std::io::Write as _;
    let dir = path.parent().context("a settings file has a directory")?;
    let mut b = std::fs::DirBuilder::new();
    b.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        b.mode(0o700);
    }
    b.create(dir)
        .with_context(|| format!("creating {}", dir.display()))?;
    let name = path
        .file_name()
        .map_or_else(|| "settings".into(), |n| n.to_string_lossy().into_owned());
    let tmp = dir.join(format!(".{name}.{}.tmp", std::process::id()));
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let written = (|| {
        let mut f = opts.open(&tmp)?;
        let mut bytes = serde_json::to_vec_pretty(value).map_err(std::io::Error::other)?;
        bytes.push(b'\n');
        f.write_all(&bytes)?;
        f.sync_all()?;
        std::fs::rename(&tmp, path)
    })();
    if let Err(e) = written {
        let _ = std::fs::remove_file(&tmp);
        return Err(e).with_context(|| format!("writing {}", path.display()));
    }
    Ok(())
}

/// A credentials file must be readable by its owner only.
fn check_private(path: &Path) -> anyhow::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let meta = match std::fs::metadata(path) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };
        let mode = meta.permissions().mode() & 0o777;
        if mode & 0o077 != 0 {
            bail!(
                "{0} can be read by other users (mode {mode:o}); its keys are not used. Run \
                 `chmod 600 {0}`, or remove it and /login again",
                path.display()
            );
        }
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saved_isolation_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let store = SettingsStore::new(dir.path());
        std::fs::create_dir_all(store.settings_path().parent().unwrap()).unwrap();
        std::fs::write(store.settings_path(), r#"{"host_owned":["isolation"]}"#).unwrap();
        let error = format!("{:#}", store.load().unwrap_err());
        assert!(error.contains("isolation is set only by"));
        assert!(error.contains("config unset host-owned"), "{error}");
    }

    #[test]
    fn a_refused_saved_host_owned_can_still_be_unset_or_replaced() {
        for saved in [r#"["isolation"]"#, r#"["no-such-feature"]"#] {
            let dir = tempfile::tempdir().unwrap();
            let store = SettingsStore::new(dir.path());
            std::fs::create_dir_all(store.settings_path().parent().unwrap()).unwrap();
            std::fs::write(
                store.settings_path(),
                format!(r#"{{"host_owned":{saved},"backend":"docker"}}"#),
            )
            .unwrap();
            assert!(store.load().is_err(), "{saved}");
            assert!(store.saved().is_err(), "{saved}");

            let s = store.update(|s| s.host_owned = None).unwrap();
            assert_eq!(s.host_owned, None);
            let s = store.load().unwrap();
            assert_eq!(s.host_owned, None);
            // The rest of the file is kept.
            assert_eq!(s.backend.as_deref(), Some("docker"));

            std::fs::write(
                store.settings_path(),
                format!(r#"{{"host_owned":{saved}}}"#),
            )
            .unwrap();
            store
                .update(|s| s.host_owned = Some(vec!["browser".into()]))
                .unwrap();
            assert_eq!(
                store.load().unwrap().host_owned,
                Some(vec!["browser".to_owned()])
            );
        }
    }

    #[test]
    fn a_saved_extension_ownership_set_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let store = SettingsStore::new(dir.path());
        store
            .update(|s| {
                s.host_owned = Some(vec!["memory".into(), "knowledge".into()]);
            })
            .unwrap();
        assert_eq!(
            store.load().unwrap().host_owned,
            Some(vec!["memory".to_owned(), "knowledge".to_owned()])
        );
    }

    #[test]
    fn keys_are_saved_privately_and_removed() {
        let dir = tempfile::tempdir().unwrap();
        let store = SettingsStore::new(dir.path());
        assert!(store.saved_key_providers().unwrap().is_empty());
        assert!(!store.remove_key(ProviderArg::Anthropic).unwrap());

        store
            .set_key(ProviderArg::Anthropic, &Secret::new("sk-ant-1"))
            .unwrap();
        store
            .set_key(ProviderArg::Openrouter, &Secret::new("or-1"))
            .unwrap();
        store
            .set_key(ProviderArg::Anthropic, &Secret::new("sk-ant-2"))
            .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&store.credentials_path()), 0o600);
            assert_eq!(mode(&dir.path().join("agent")), 0o700);
        }
        let saved = store.saved().unwrap();
        assert_eq!(
            saved.key(ProviderArg::Anthropic).unwrap().expose(),
            "sk-ant-2"
        );
        assert_eq!(saved.key(ProviderArg::Openrouter).unwrap().expose(), "or-1");
        assert!(!format!("{saved:?}").contains("sk-ant"));
        // No temporary file is left behind.
        let names: Vec<String> = std::fs::read_dir(dir.path().join("agent"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, [CREDENTIALS_FILE]);

        assert!(store.remove_key(ProviderArg::Anthropic).unwrap());
        assert_eq!(store.saved_key_providers().unwrap(), ["openrouter"]);
        assert!(store.saved().unwrap().key(ProviderArg::Anthropic).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn a_credentials_file_others_can_read_is_refused() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let store = SettingsStore::new(dir.path());
        store
            .set_key(ProviderArg::Anthropic, &Secret::new("sk-ant-1"))
            .unwrap();
        let path = store.credentials_path();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let e = store.saved().unwrap_err().to_string();
        assert!(
            e.contains("can be read by other users") && e.contains("chmod 600"),
            "{e}"
        );
        assert!(
            store
                .set_key(ProviderArg::Openai, &Secret::new("x"))
                .is_err()
        );
    }

    #[test]
    fn subq_settings_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let store = SettingsStore::new(dir.path());
        store
            .update(|s| {
                s.provider = Some("subq".into());
                s.models.insert("subq".into(), "subq-savant-1.4".into());
            })
            .unwrap();
        let subq = crate::llm::provider::parse_provider("subq").unwrap();
        store.set_key(subq, &Secret::new("subq-test-key")).unwrap();
        let saved = SettingsStore::new(dir.path()).saved().unwrap();
        assert_eq!(saved.provider, Some(subq));
        assert_eq!(saved.model(subq), Some("subq-savant-1.4"));
        assert_eq!(saved.key(subq).unwrap().expose(), "subq-test-key");
    }

    #[test]
    fn defaults_round_trip_and_unknown_names_are_errors() {
        let dir = tempfile::tempdir().unwrap();
        let store = SettingsStore::new(dir.path());
        assert_eq!(store.load().unwrap(), Settings::default());
        store
            .update(|s| {
                s.backend = Some("libkrun".into());
                s.provider = Some("openrouter".into());
                s.models.insert("openrouter".into(), "vendor/model".into());
            })
            .unwrap();
        let s = store.load().unwrap();
        assert_eq!(s.backend.as_deref(), Some("libkrun"));
        let saved = store.saved().unwrap();
        assert_eq!(saved.provider, Some(ProviderArg::Openrouter));
        assert_eq!(saved.model(ProviderArg::Openrouter), Some("vendor/model"));
        store.update(|s| s.backend = None).unwrap();
        let text = std::fs::read_to_string(store.settings_path()).unwrap();
        assert!(!text.contains("backend"), "{text}");

        store
            .update(|s| s.provider = Some("bedrock".into()))
            .unwrap();
        let e = store.saved().unwrap_err().to_string();
        assert!(
            e.contains(SETTINGS_FILE) && e.contains("unknown provider"),
            "{e}"
        );
        std::fs::write(store.settings_path(), "{not json").unwrap();
        let e = format!("{:#}", store.load().unwrap_err());
        assert!(e.contains("parsing"), "{e}");
    }

    /// The Console preset `opencode` is now `opencode-go`: a saved default, model and key are
    /// read under the new name, and the files hold the new name after the next save.
    #[test]
    fn the_old_opencode_name_is_read_as_opencode_go_and_rewritten_on_save() {
        let dir = tempfile::tempdir().unwrap();
        let store = SettingsStore::new(dir.path());
        std::fs::create_dir_all(store.settings_path().parent().unwrap()).unwrap();
        std::fs::write(
            store.settings_path(),
            r#"{"provider":"opencode","models":{"opencode":"some-model","openrouter":"m2"}}"#,
        )
        .unwrap();
        write_json(
            &store.credentials_path(),
            &Credentials {
                keys: BTreeMap::from([
                    ("opencode".to_owned(), "old-key".to_owned()),
                    ("openrouter".to_owned(), "or-key".to_owned()),
                ]),
            },
        )
        .unwrap();

        let saved = store.saved().unwrap();
        assert_eq!(saved.provider, Some(ProviderArg::OpencodeGo));
        assert!(
            saved
                .models
                .contains(&(ProviderArg::OpencodeGo, "some-model".to_owned()))
        );
        assert_eq!(
            saved.key(ProviderArg::OpencodeGo).unwrap().expose(),
            "old-key"
        );
        assert_eq!(
            store.saved_key_providers().unwrap(),
            ["opencode-go", "openrouter"]
        );
        // Nothing is rewritten by reading.
        let raw = |p: PathBuf| std::fs::read_to_string(p).unwrap();
        assert!(raw(store.credentials_path()).contains("\"opencode\""));

        // The next save writes the new name only.
        store
            .set_key(ProviderArg::Openrouter, &Secret::new("or-key-2"))
            .unwrap();
        store.update(|s| s.backend = Some("docker".into())).unwrap();
        let c = raw(store.credentials_path());
        assert!(c.contains("\"opencode-go\": \"old-key\""), "{c}");
        assert!(!c.contains("\"opencode\""), "{c}");
        let st = raw(store.settings_path());
        assert!(st.contains("\"provider\": \"opencode-go\""), "{st}");
        assert!(!st.contains("\"opencode\""), "{st}");
        assert_eq!(
            store
                .saved()
                .unwrap()
                .key(ProviderArg::OpencodeGo)
                .unwrap()
                .expose(),
            "old-key"
        );

        // A key already saved under the new name wins over the old one.
        write_json(
            &store.credentials_path(),
            &Credentials {
                keys: BTreeMap::from([
                    ("opencode".to_owned(), "old-key".to_owned()),
                    ("opencode-go".to_owned(), "go-key".to_owned()),
                ]),
            },
        )
        .unwrap();
        let saved = store.saved().unwrap();
        assert_eq!(
            saved.key(ProviderArg::OpencodeGo).unwrap().expose(),
            "go-key"
        );
        assert!(store.remove_key(ProviderArg::OpencodeGo).unwrap());
        assert!(store.saved_key_providers().unwrap().is_empty());
    }
}
