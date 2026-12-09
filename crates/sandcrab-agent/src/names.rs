//! The agent's names, and the old ones that keep working during 0.4.x (#23).
//!
//! The agent was called `crabagent`, and its variables `CRABAGENT_*`. It is now
//! `sandcrab-agent`, with `SANDCRAB_AGENT_*` variables. The old binary name still works (a
//! second binary, or a link of that name: `--version` and `--help` follow the name it was
//! started by), and so does every old variable, from the environment and from a `.env`
//! file, read as the old spelling of its new name. The process says so once, on stderr
//! ([`old_names_notice`]).

use std::ffi::OsStr;
use std::path::Path;

/// The agent's name: the binary, `agentInfo.name` in ACP, the user agent, the prefix of
/// what it prints to stderr.
pub const NAME: &str = "sandcrab-agent";
/// The name it had before 0.4.0, still a binary name during 0.4.x.
pub const OLD_NAME: &str = "crabagent";
/// The prefix of the agent's variables.
pub const ENV_PREFIX: &str = "SANDCRAB_AGENT_";
/// The prefix they had before 0.4.0, still read during 0.4.x.
pub const OLD_ENV_PREFIX: &str = "CRABAGENT_";

/// The name to show for `--version` and `--help`: [`OLD_NAME`] when the process was started
/// by that name (`argv[0]`, any directory, an `.exe` suffix ignored), else [`NAME`].
#[must_use]
pub fn program_name(argv0: Option<&OsStr>) -> &'static str {
    let stem = argv0
        .map(Path::new)
        .and_then(Path::file_name)
        .and_then(OsStr::to_str)
        .map(|n| n.strip_suffix(".exe").unwrap_or(n));
    if stem == Some(OLD_NAME) {
        OLD_NAME
    } else {
        NAME
    }
}

/// `SANDCRAB_AGENT_X` -> `CRABAGENT_X`. `None` for any other name: only the agent's own
/// variables had another spelling.
#[must_use]
pub fn old_spelling(name: &str) -> Option<String> {
    let rest = name.strip_prefix(ENV_PREFIX)?;
    (!rest.is_empty()).then(|| format!("{OLD_ENV_PREFIX}{rest}"))
}

/// `CRABAGENT_X` -> `SANDCRAB_AGENT_X`.
#[must_use]
pub fn new_spelling(old: &str) -> Option<String> {
    let rest = old.strip_prefix(OLD_ENV_PREFIX)?;
    (!rest.is_empty()).then(|| format!("{ENV_PREFIX}{rest}"))
}

/// The names a setting is read by, the current one first: `[name]`, or `[name, old name]`
/// for one of the agent's own variables.
#[must_use]
pub fn spellings(name: &str) -> Vec<String> {
    let mut out = vec![name.to_owned()];
    out.extend(old_spelling(name));
    out
}

/// Whether a variable's value counts as set: empty or blank values do not, as everywhere
/// in the agent.
#[must_use]
pub fn is_set(value: Option<&str>) -> bool {
    value.is_some_and(|v| !v.trim().is_empty())
}

/// Read the setting `name` with `read`, which looks a variable up in one place: the first
/// spelling that is set ([`spellings`]), the current one first.
#[must_use]
pub fn read(name: &str, read: &dyn Fn(&str) -> Option<String>) -> Option<String> {
    spellings(name)
        .into_iter()
        .find_map(|k| read(&k).filter(|v| is_set(Some(v))))
}

/// The one line said on stderr when old variables are set. `env`: the names set in the
/// process environment; `file`: the names a `.env` file sets, with the file's path. `None`
/// when no old name is among them.
#[must_use]
pub fn old_names_notice<'a>(
    env: impl IntoIterator<Item = &'a str>,
    file: Option<(&Path, &mut dyn Iterator<Item = &'a str>)>,
) -> Option<String> {
    let mut said: Vec<String> = Vec::new();
    let mut found = |names: &mut dyn Iterator<Item = &'a str>, from: &str| {
        let mut old: Vec<&str> = names
            .filter(|n| new_spelling(n).is_some())
            .collect::<Vec<_>>();
        old.sort_unstable();
        old.dedup();
        if !old.is_empty() {
            said.push(format!("{} ({from})", old.join(", ")));
        }
    };
    found(&mut env.into_iter(), "environment");
    if let Some((path, names)) = file {
        found(names, &path.display().to_string());
    }
    if said.is_empty() {
        return None;
    }
    Some(format!(
        "{NAME}: old variable names: {}. They still work in 0.4.x; rename {OLD_ENV_PREFIX}* \
         to {ENV_PREFIX}* (where both are set, {ENV_PREFIX}* wins)",
        said.join("; ")
    ))
}

/// The names of the process environment whose value is set ([`is_set`]).
#[must_use]
pub fn process_env_names() -> Vec<String> {
    std::env::vars_os()
        .filter(|(_, v)| !v.to_string_lossy().trim().is_empty())
        .filter_map(|(k, _)| k.into_string().ok())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_old_binary_name_is_recognised_by_its_file_name() {
        let name = |s: &str| program_name(Some(OsStr::new(s)));
        assert_eq!(name("crabagent"), OLD_NAME);
        assert_eq!(
            name("/opt/polvo-harness/crabagent/current/crabagent"),
            OLD_NAME
        );
        assert_eq!(name("crabagent.exe"), OLD_NAME);
        assert_eq!(name("sandcrab-agent"), NAME);
        assert_eq!(name("/usr/local/bin/sandcrab-agent"), NAME);
        // Anything else, a renamed copy included, is the new name.
        assert_eq!(name("crabagent-0.3.0"), NAME);
        assert_eq!(name("/crabagent/x"), NAME);
        assert_eq!(program_name(None), NAME);
    }

    #[test]
    fn every_agent_variable_has_its_old_spelling() {
        assert_eq!(
            old_spelling("SANDCRAB_AGENT_MODEL").as_deref(),
            Some("CRABAGENT_MODEL")
        );
        assert_eq!(
            old_spelling("SANDCRAB_AGENT_API_KEY_ENV").as_deref(),
            Some("CRABAGENT_API_KEY_ENV")
        );
        assert_eq!(old_spelling("SANDCRAB_HOME"), None);
        assert_eq!(old_spelling("ANTHROPIC_API_KEY"), None);
        assert_eq!(old_spelling("SANDCRAB_AGENT_"), None);
        assert_eq!(
            new_spelling("CRABAGENT_ALLOWED_ROOTS").as_deref(),
            Some("SANDCRAB_AGENT_ALLOWED_ROOTS")
        );
        assert_eq!(new_spelling("CRABAGENT_"), None);
        assert_eq!(spellings("ANTHROPIC_BASE_URL"), ["ANTHROPIC_BASE_URL"]);
        assert_eq!(
            spellings("SANDCRAB_AGENT_BASE_URL"),
            ["SANDCRAB_AGENT_BASE_URL", "CRABAGENT_BASE_URL"]
        );
    }

    #[test]
    fn the_new_spelling_wins_and_blank_values_do_not_count() {
        let vars = |pairs: &'static [(&'static str, &'static str)]| {
            move |k: &str| {
                pairs
                    .iter()
                    .find(|(n, _)| *n == k)
                    .map(|(_, v)| (*v).to_owned())
            }
        };
        let old_only = vars(&[("CRABAGENT_MODEL", "old")]);
        assert_eq!(
            read("SANDCRAB_AGENT_MODEL", &old_only).as_deref(),
            Some("old")
        );
        let both = vars(&[("CRABAGENT_MODEL", "old"), ("SANDCRAB_AGENT_MODEL", "new")]);
        assert_eq!(read("SANDCRAB_AGENT_MODEL", &both).as_deref(), Some("new"));
        let blank_new = vars(&[("CRABAGENT_MODEL", "old"), ("SANDCRAB_AGENT_MODEL", " ")]);
        assert_eq!(
            read("SANDCRAB_AGENT_MODEL", &blank_new).as_deref(),
            Some("old")
        );
        let none = vars(&[("CRABAGENT_MODEL", "")]);
        assert_eq!(read("SANDCRAB_AGENT_MODEL", &none), None);
        // Other variables have one spelling only.
        let other = vars(&[("CRABAGENT_ANTHROPIC_BASE_URL", "x")]);
        assert_eq!(read("ANTHROPIC_BASE_URL", &other), None);
    }

    #[test]
    fn one_notice_names_every_old_variable_and_where_it_was_set() {
        assert_eq!(
            old_names_notice(["SANDCRAB_AGENT_MODEL", "PATH"], None),
            None
        );
        let path = Path::new("/w/.env");
        let mut file = ["CRABAGENT_BASE_URL", "ANTHROPIC_API_KEY"].into_iter();
        let n = old_names_notice(
            [
                "CRABAGENT_PROVIDER",
                "PATH",
                "CRABAGENT_MODEL",
                "CRABAGENT_MODEL",
            ],
            Some((path, &mut file)),
        )
        .unwrap();
        assert!(!n.contains('\n'), "one line: {n}");
        assert!(n.starts_with("sandcrab-agent: "), "{n}");
        assert!(
            n.contains("CRABAGENT_MODEL, CRABAGENT_PROVIDER (environment)"),
            "{n}"
        );
        assert!(n.contains("CRABAGENT_BASE_URL (/w/.env)"), "{n}");
        assert!(!n.contains("PATH") && !n.contains("ANTHROPIC"), "{n}");
        assert!(n.contains("SANDCRAB_AGENT_* wins"), "{n}");
        let mut file = ["CRABAGENT_MODEL"].into_iter();
        let n = old_names_notice(std::iter::empty(), Some((path, &mut file))).unwrap();
        assert!(n.contains("CRABAGENT_MODEL (/w/.env)") && !n.contains("environment"));
    }
}
