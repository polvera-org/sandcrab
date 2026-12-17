//! The agent's names, the old one that keeps working during 0.5.x, and the removed ones
//! (#140).
//!
//! The agent is `crab`. It was `sandcrab-agent` in 0.4.x, and that name still works during
//! 0.5.x: a second binary, or a link of that name (`--version` and `--help` follow the name
//! it was started by), with one line on stderr ([`old_name_notice`]). Its variables keep
//! their `SANDCRAB_AGENT_*` names. The `crabagent` binary and the `CRABAGENT_*` variables,
//! the names before 0.4.0, are gone: a `CRABAGENT_*` variable that is still set, in the
//! environment or in a `.env` file, is not read, and the process says so once, on stderr
//! ([`removed_names_notice`]).

use std::ffi::OsStr;
use std::path::Path;

/// The agent's name: the binary, `agentInfo.name` in ACP, the user agent, the prefix of
/// what it prints to stderr.
pub const NAME: &str = "crab";
/// The name it had in 0.4.x, still a binary name during 0.5.x.
pub const OLD_NAME: &str = "sandcrab-agent";
/// The prefix of the agent's variables.
pub const ENV_PREFIX: &str = "SANDCRAB_AGENT_";
/// The prefix they had before 0.4.0, no longer read since 0.5.0.
pub const REMOVED_ENV_PREFIX: &str = "CRABAGENT_";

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

/// The one line said on stderr when the process was started by [`OLD_NAME`]; `None` for
/// any other name.
#[must_use]
pub fn old_name_notice(program: &str) -> Option<String> {
    (program == OLD_NAME).then(|| {
        format!("{OLD_NAME} is now {NAME}; the old name works during 0.5.x, run {NAME} instead")
    })
}

/// `CRABAGENT_X` -> `SANDCRAB_AGENT_X`: the name a removed variable is read by now. `None`
/// for any other name.
#[must_use]
pub fn current_spelling(removed: &str) -> Option<String> {
    let rest = removed.strip_prefix(REMOVED_ENV_PREFIX)?;
    (!rest.is_empty()).then(|| format!("{ENV_PREFIX}{rest}"))
}

/// Whether a variable's value counts as set: empty or blank values do not, as everywhere
/// in the agent.
#[must_use]
pub fn is_set(value: Option<&str>) -> bool {
    value.is_some_and(|v| !v.trim().is_empty())
}

/// Read the setting `name` with `read`, which looks a variable up in one place: its value
/// when it is set ([`is_set`]).
#[must_use]
pub fn read(name: &str, read: &dyn Fn(&str) -> Option<String>) -> Option<String> {
    read(name).filter(|v| is_set(Some(v)))
}

/// The one line said on stderr when removed variables (`CRABAGENT_*`) are set. `env`: the
/// names set in the process environment; `file`: the names a `.env` file sets, with the
/// file's path. `None` when no removed name is among them.
#[must_use]
pub fn removed_names_notice<'a>(
    env: impl IntoIterator<Item = &'a str>,
    file: Option<(&Path, &mut dyn Iterator<Item = &'a str>)>,
) -> Option<String> {
    let mut said: Vec<String> = Vec::new();
    let mut found = |names: &mut dyn Iterator<Item = &'a str>, from: &str| {
        let mut removed: Vec<&str> = names
            .filter(|n| current_spelling(n).is_some())
            .collect::<Vec<_>>();
        removed.sort_unstable();
        removed.dedup();
        for n in removed {
            if let Some(now) = current_spelling(n) {
                said.push(format!("{n} ({from}; use {now})"));
            }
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
        "{NAME}: {REMOVED_ENV_PREFIX}* variables are no longer read (since 0.5.0): {}",
        said.join(", ")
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
        assert_eq!(name("sandcrab-agent"), OLD_NAME);
        assert_eq!(
            name("/opt/polvo-harness/sandcrab-agent/current/sandcrab-agent"),
            OLD_NAME
        );
        assert_eq!(name("sandcrab-agent.exe"), OLD_NAME);
        assert_eq!(name("crab"), NAME);
        assert_eq!(name("/usr/local/bin/crab"), NAME);
        // Anything else, a renamed copy and the removed `crabagent` included, is the new name.
        assert_eq!(name("sandcrab-agent-0.4.2"), NAME);
        assert_eq!(name("/sandcrab-agent/x"), NAME);
        assert_eq!(name("crabagent"), NAME);
        assert_eq!(program_name(None), NAME);
    }

    #[test]
    fn the_old_binary_name_gets_one_line() {
        let n = old_name_notice(OLD_NAME).unwrap();
        assert!(!n.contains('\n'), "{n}");
        assert!(n.contains("sandcrab-agent is now crab"), "{n}");
        assert_eq!(old_name_notice(NAME), None);
    }

    #[test]
    fn removed_variables_are_not_read() {
        assert_eq!(
            current_spelling("CRABAGENT_ALLOWED_ROOTS").as_deref(),
            Some("SANDCRAB_AGENT_ALLOWED_ROOTS")
        );
        assert_eq!(current_spelling("CRABAGENT_"), None);
        assert_eq!(current_spelling("SANDCRAB_AGENT_MODEL"), None);
        let vars = |pairs: &'static [(&'static str, &'static str)]| {
            move |k: &str| {
                pairs
                    .iter()
                    .find(|(n, _)| *n == k)
                    .map(|(_, v)| (*v).to_owned())
            }
        };
        let removed_only = vars(&[("CRABAGENT_MODEL", "old")]);
        assert_eq!(read("SANDCRAB_AGENT_MODEL", &removed_only), None);
        let both = vars(&[("CRABAGENT_MODEL", "old"), ("SANDCRAB_AGENT_MODEL", "new")]);
        assert_eq!(read("SANDCRAB_AGENT_MODEL", &both).as_deref(), Some("new"));
        let blank = vars(&[("SANDCRAB_AGENT_MODEL", " ")]);
        assert_eq!(read("SANDCRAB_AGENT_MODEL", &blank), None);
    }

    #[test]
    fn one_notice_names_every_removed_variable_its_current_name_and_where_it_was_set() {
        assert_eq!(
            removed_names_notice(["SANDCRAB_AGENT_MODEL", "PATH"], None),
            None
        );
        let path = Path::new("/w/.env");
        let mut file = ["CRABAGENT_BASE_URL", "ANTHROPIC_API_KEY"].into_iter();
        let n = removed_names_notice(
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
        assert!(n.starts_with("crab: "), "{n}");
        assert!(n.contains("no longer read"), "{n}");
        assert!(
            n.contains(
                "CRABAGENT_MODEL (environment; use SANDCRAB_AGENT_MODEL), \
                 CRABAGENT_PROVIDER (environment; use SANDCRAB_AGENT_PROVIDER)"
            ),
            "{n}"
        );
        assert!(
            n.contains("CRABAGENT_BASE_URL (/w/.env; use SANDCRAB_AGENT_BASE_URL)"),
            "{n}"
        );
        assert!(!n.contains("PATH") && !n.contains("ANTHROPIC"), "{n}");
        let mut file = ["CRABAGENT_MODEL"].into_iter();
        let n = removed_names_notice(std::iter::empty(), Some((path, &mut file))).unwrap();
        assert!(n.contains("CRABAGENT_MODEL (/w/.env") && !n.contains("environment"));
    }
}
