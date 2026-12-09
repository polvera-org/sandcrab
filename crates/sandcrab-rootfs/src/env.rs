//! The environment of a microVM sandbox's commands: the image's `ENV`, then the caller's on top.
//!
//! `docker export` keeps an image's files but not its config, so a microVM backend would run
//! commands without the image's `ENV` (`HOME=/home/sandcrab`, `XDG_*`, `PATH`, ...). The rootfs
//! build records `Config.Env` in the manifest ([`crate::RootfsManifest::image_env`]) and the
//! backends send [`sandbox_env`] to guest init, the same rule Docker applies to a container.

use std::collections::BTreeMap;

/// `image_env` (`KEY=value` entries, as in `docker image inspect .Config.Env`) with `caller`
/// on top: a caller value wins, as `docker run --env` does over the image's `ENV`.
///
/// An entry with no `=` or an empty name sets nothing (Docker reads `KEY` alone as "take it
/// from the client", which has no meaning here), and a later entry wins over an earlier one.
/// Names and values are otherwise passed as they are: guest init refuses a name or value it
/// cannot set, so a broken image fails at start instead of running with part of its `ENV`.
#[must_use]
pub fn sandbox_env(
    image_env: &[String],
    caller: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    let mut env: BTreeMap<String, String> = image_env
        .iter()
        .filter_map(|entry| entry.split_once('='))
        .filter(|(name, _)| !name.is_empty())
        .map(|(name, value)| (name.to_owned(), value.to_owned()))
        .collect();
    env.extend(caller.iter().map(|(k, v)| (k.clone(), v.clone())));
    env
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map(kv: &[(&str, &str)]) -> BTreeMap<String, String> {
        kv.iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    fn image(entries: &[&str]) -> Vec<String> {
        entries.iter().map(|e| (*e).to_owned()).collect()
    }

    #[test]
    fn image_env_reaches_commands() {
        let env = sandbox_env(
            &image(&[
                "PATH=/usr/local/bin:/usr/bin:/bin",
                "HOME=/home/sandcrab",
                "XDG_CACHE_HOME=/home/sandcrab/.cache",
            ]),
            &BTreeMap::new(),
        );
        assert_eq!(
            env,
            map(&[
                ("PATH", "/usr/local/bin:/usr/bin:/bin"),
                ("HOME", "/home/sandcrab"),
                ("XDG_CACHE_HOME", "/home/sandcrab/.cache"),
            ])
        );
    }

    #[test]
    fn caller_env_wins_over_the_image() {
        let env = sandbox_env(
            &image(&["HOME=/home/sandcrab", "LANG=C.UTF-8"]),
            &map(&[("HOME", "/root"), ("TOKEN", "s3cret")]),
        );
        assert_eq!(
            env,
            map(&[("HOME", "/root"), ("LANG", "C.UTF-8"), ("TOKEN", "s3cret")])
        );
    }

    #[test]
    fn values_split_at_the_first_equals_sign() {
        let env = sandbox_env(&image(&["OPTS=a=b=c", "EMPTY="]), &BTreeMap::new());
        assert_eq!(env, map(&[("OPTS", "a=b=c"), ("EMPTY", "")]));
    }

    #[test]
    fn entries_without_a_name_or_value_set_nothing() {
        let env = sandbox_env(&image(&["NOVALUE", "=x", "A=1"]), &BTreeMap::new());
        assert_eq!(env, map(&[("A", "1")]));
    }

    #[test]
    fn a_later_image_entry_wins() {
        let env = sandbox_env(&image(&["A=1", "A=2"]), &BTreeMap::new());
        assert_eq!(env, map(&[("A", "2")]));
    }

    #[test]
    fn no_image_env_is_the_caller_env() {
        let caller = map(&[("A", "1")]);
        assert_eq!(sandbox_env(&[], &caller), caller);
    }
}
