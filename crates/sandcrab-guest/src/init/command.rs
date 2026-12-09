//! The `crabd serve` child command that `crabd init` spawns as the sandbox user.

use std::{
    ffi::OsStr,
    os::unix::process::CommandExt,
    path::Path,
    process::{Command, Stdio},
};

use super::config::ValidatedConfig;

/// `PATH` when the config does not set one.
pub const DEFAULT_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

/// Build `crabd serve --vsock <tools_port> --default-cwd <cwd> [--forward-port <p>]...`
/// running as the sandbox user. The `RLIMIT_NOFILE` of `nofile` is not set here (that would
/// need `pre_exec`): PID 1 sets it around the spawn so the child inherits it.
///
/// Privilege drop is done by `std` in the child between `fork` and `exec`, in the safe order:
/// `setgroups(0, NULL)` (std does this itself when the parent is root and no supplementary
/// groups were requested), then `setgid`, then `setuid`. The environment is cleared and
/// rebuilt from the config, so nothing from PID 1's environment (kernel cmdline leftovers)
/// leaks into tool processes.
#[must_use]
pub fn serve_command(exe: &Path, v: &ValidatedConfig) -> Command {
    let cfg = &v.config;
    let mut cmd = Command::new(exe);
    cmd.arg0("crabd")
        .arg("serve")
        .arg("--vsock")
        .arg(cfg.tools_port.to_string())
        .arg("--default-cwd")
        .arg(&v.default_cwd);
    for port in &cfg.forward_ports {
        cmd.arg("--forward-port").arg(port.to_string());
    }
    cmd.current_dir(&v.default_cwd)
        .env_clear()
        .env("PATH", DEFAULT_PATH)
        // `HOME` defaults: the config env below wins, and the microVM backends send the image's
        // `ENV` there (`HOME=/home/sandcrab` in the templates). The working directory is the
        // last resort, only for an image with no `HOME` at all: it is often a host directory,
        // so caches and dotfiles written to `HOME` would land in it (#83).
        .env(
            "HOME",
            cfg.user.home.as_deref().unwrap_or(v.default_cwd.as_path()),
        )
        .env("HOSTNAME", &cfg.hostname)
        .env("SANDCRAB_SANDBOX_ID", &cfg.sandbox_id)
        .stdin(Stdio::null())
        .uid(cfg.user.uid)
        .gid(cfg.user.gid);
    if let Some(name) = &cfg.user.name {
        cmd.env("USER", name).env("LOGNAME", name);
    }
    // Config env last so it can override the defaults above (e.g. PATH).
    cmd.envs(cfg.env.iter().map(|(k, v)| (OsStr::new(k), OsStr::new(v))));
    cmd
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::init::config::validate_config;
    use sandcrab_protocol::init::{InitConfig, InitUser};
    use std::{collections::BTreeMap, ffi::OsString};

    fn validated(env: &[(&str, &str)], home: Option<&str>) -> ValidatedConfig {
        validate_config(config(env, home)).unwrap()
    }

    fn config(env: &[(&str, &str)], home: Option<&str>) -> InitConfig {
        InitConfig {
            sandbox_id: "sb-1".into(),
            hostname: "box".into(),
            user: InitUser {
                uid: 1000,
                gid: 1001,
                home: home.map(Into::into),
                name: Some("agent".into()),
            },
            env: env
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect(),
            default_cwd: "/workspace".into(),
            mounts: vec![],
            network: false,
            dns: vec![],
            tools_port: 2048,
            host_time_unix_ms: None,
            tmp_exec: false,
            tmp_size_mb: None,
            pids_max: None,
            nofile: None,
            forward_ports: Vec::new(),
        }
    }

    fn envs(cmd: &Command) -> BTreeMap<OsString, Option<OsString>> {
        cmd.get_envs()
            .map(|(k, v)| (k.to_owned(), v.map(OsStr::to_owned)))
            .collect()
    }

    #[test]
    fn args_cwd_and_env() {
        let cmd = serve_command(
            Path::new("/proc/self/exe"),
            &validated(&[("TOKEN", "s3cret")], None),
        );
        assert_eq!(cmd.get_program(), "/proc/self/exe");
        let args: Vec<_> = cmd.get_args().collect();
        assert_eq!(
            args,
            ["serve", "--vsock", "2048", "--default-cwd", "/workspace"]
        );
        assert_eq!(cmd.get_current_dir(), Some(Path::new("/workspace")));
        let e = envs(&cmd);
        assert_eq!(
            e[OsStr::new("TOKEN")].as_deref(),
            Some(OsStr::new("s3cret"))
        );
        assert_eq!(
            e[OsStr::new("HOME")].as_deref(),
            Some(OsStr::new("/workspace"))
        );
        assert_eq!(e[OsStr::new("USER")].as_deref(), Some(OsStr::new("agent")));
        assert_eq!(
            e[OsStr::new("PATH")].as_deref(),
            Some(OsStr::new(DEFAULT_PATH))
        );
    }

    #[test]
    fn forward_ports_become_flags() {
        let mut c = config(&[], None);
        c.forward_ports = vec![5432, 6379];
        let cmd = serve_command(Path::new("/sbin/crabd"), &validate_config(c).unwrap());
        let args: Vec<_> = cmd.get_args().collect();
        assert_eq!(
            args,
            [
                "serve",
                "--vsock",
                "2048",
                "--default-cwd",
                "/workspace",
                "--forward-port",
                "5432",
                "--forward-port",
                "6379"
            ]
        );
    }

    /// #83: an image's `HOME` (sent in the config env) wins over the working directory, and
    /// the caller's `XDG_*` and other values reach the tools as they are.
    #[test]
    fn image_home_wins_over_the_working_directory() {
        let cmd = serve_command(
            Path::new("/sbin/crabd"),
            &validated(
                &[
                    ("HOME", "/home/sandcrab"),
                    ("XDG_CACHE_HOME", "/home/sandcrab/.cache"),
                ],
                None,
            ),
        );
        let e = envs(&cmd);
        assert_eq!(
            e[OsStr::new("HOME")].as_deref(),
            Some(OsStr::new("/home/sandcrab"))
        );
        assert_eq!(
            e[OsStr::new("XDG_CACHE_HOME")].as_deref(),
            Some(OsStr::new("/home/sandcrab/.cache"))
        );
        assert_eq!(cmd.get_current_dir(), Some(Path::new("/workspace")));
        // Over a configured home too.
        let cmd = serve_command(
            Path::new("/sbin/crabd"),
            &validated(&[("HOME", "/home/sandcrab")], Some("/home/agent")),
        );
        assert_eq!(
            envs(&cmd)[OsStr::new("HOME")].as_deref(),
            Some(OsStr::new("/home/sandcrab"))
        );
    }

    /// The working directory is `HOME` only when nothing names one.
    #[test]
    fn working_directory_is_home_only_without_any_home() {
        let cmd = serve_command(Path::new("/sbin/crabd"), &validated(&[("A", "1")], None));
        assert_eq!(
            envs(&cmd)[OsStr::new("HOME")].as_deref(),
            Some(OsStr::new("/workspace"))
        );
    }

    #[test]
    fn config_env_overrides_defaults() {
        let cmd = serve_command(
            Path::new("/sbin/crabd"),
            &validated(&[("PATH", "/opt/bin")], Some("/home/agent")),
        );
        let e = envs(&cmd);
        assert_eq!(
            e[OsStr::new("PATH")].as_deref(),
            Some(OsStr::new("/opt/bin"))
        );
        assert_eq!(
            e[OsStr::new("HOME")].as_deref(),
            Some(OsStr::new("/home/agent"))
        );
    }
}
