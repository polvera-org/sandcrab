//! Zero-config start of the `sandcrab-agent` command line: the backend it picks, says and
//! checks (never a fallback), the saved defaults and keys it uses after flags and
//! variables, and `sandcrab-agent config`. Runs the binary; needs no Docker, no VM and no
//! network: every run here stops at the backend check, before a sandbox.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const BIN: &str = env!("CARGO_BIN_EXE_sandcrab-agent");

struct Dirs {
    _tmp: tempfile::TempDir,
    root: PathBuf,
}

impl Dirs {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        std::fs::create_dir_all(root.join("work/.git")).unwrap();
        std::fs::create_dir_all(root.join("state")).unwrap();
        Self { _tmp: tmp, root }
    }

    fn state(&self) -> PathBuf {
        self.root.join("state")
    }

    /// Write a file of the saved settings, as `/login` and `sandcrab-agent config` do.
    fn save(&self, name: &str, json: &str, mode: u32) {
        let dir = self.state().join("agent");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(name);
        std::fs::write(&path, json).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
        }
        #[cfg(not(unix))]
        let _ = mode;
    }

    /// The command line with exactly `env` (nothing inherited) and `args`, stdin closed;
    /// exit code and stderr (stdout too, for `config`).
    fn run(&self, env: &[(&str, &str)], args: &[&str]) -> (Option<i32>, String, String) {
        let out = Command::new(BIN)
            .env_clear()
            .env("SANDCRAB_HOME", self.state())
            .env("HOME", &self.root)
            // No `crabd` here: every backend stops at its check, whatever the host has.
            .env("SANDCRAB_CRABD", self.root.join("no-crabd"))
            .envs(env.iter().copied())
            .current_dir(self.root.join("work"))
            .args(args)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        (
            out.status.code(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
            String::from_utf8_lossy(&out.stdout).into_owned(),
        )
    }
}

const KEY: [(&str, &str); 1] = [("ANTHROPIC_API_KEY", "sk-ant-test-only")];

fn platform_default() -> &'static str {
    if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        "libkrun"
    } else {
        "docker"
    }
}

#[test]
fn the_default_backend_is_said_and_one_that_is_not_ready_ends_the_run() {
    let dirs = Dirs::new();
    let (code, stderr, _) = dirs.run(&KEY, &["-p", "hi"]);
    assert_eq!(code, Some(1), "{stderr}");
    let name = platform_default();
    assert!(
        stderr.contains(&format!(
            "sandcrab-agent: backend {name} (the default on this platform"
        )),
        "{stderr}"
    );
    assert!(
        stderr.contains(&format!("backend {name} (the default on this platform"))
            && stderr.contains("is not ready")
            && stderr.contains("never falls back"),
        "{stderr}"
    );
    // Said once, whatever the backend's own check adds.
    assert_eq!(stderr.matches("never falls back").count(), 1, "{stderr}");
    // Stopped there: no other backend was tried, nothing was spawned.
    let other = if name == "docker" {
        "libkrun"
    } else {
        "docker"
    };
    assert!(!stderr.contains(&format!("backend {other}")), "{stderr}");
    assert!(!stderr.contains("spawning"), "{stderr}");
    // The same with `.` and with no arguments at all (the REPL, here without a terminal).
    for args in [&["."][..], &[]] {
        let (code, stderr, _) = dirs.run(&KEY, args);
        assert_eq!(code, Some(1), "{args:?}: {stderr}");
        assert!(stderr.contains("is not ready"), "{stderr}");
    }
}

#[cfg(all(target_os = "linux", feature = "libkrun", feature = "docker"))]
#[test]
fn a_saved_default_backend_is_used_and_the_flag_overrides_it() {
    let dirs = Dirs::new();
    dirs.save("settings.json", r#"{"backend": "libkrun"}"#, 0o600);
    let (code, stderr, _) = dirs.run(&KEY, &["-p", "hi"]);
    assert_eq!(code, Some(1), "{stderr}");
    assert!(
        stderr.contains("sandcrab-agent: backend libkrun (saved default")
            && stderr.contains("backend libkrun (saved default")
            && stderr.contains("is not ready"),
        "{stderr}"
    );
    assert!(!stderr.contains("backend docker"), "{stderr}");

    let (_, stderr, _) = dirs.run(&KEY, &["--backend", "docker", "-p", "hi"]);
    assert!(
        stderr.contains("sandcrab-agent: backend docker (chosen with --backend"),
        "{stderr}"
    );
    assert!(!stderr.contains("backend libkrun"), "{stderr}");
    // The variable is the flag's.
    let env = [KEY[0], ("SANDCRAB_BACKEND", "docker")];
    let (_, stderr, _) = dirs.run(&env, &["-p", "hi"]);
    assert!(stderr.contains("backend docker (chosen with"), "{stderr}");

    // A saved backend this build does not know: said, with the file.
    dirs.save("settings.json", r#"{"backend": "qemu"}"#, 0o600);
    let (code, stderr, _) = dirs.run(&KEY, &["-p", "hi"]);
    assert_eq!(code, Some(1), "{stderr}");
    assert!(
        stderr.contains("saved default backend") && stderr.contains("settings.json"),
        "{stderr}"
    );
}

#[test]
fn config_saves_and_shows_the_defaults() {
    let dirs = Dirs::new();
    let (code, _, out) = dirs.run(&[], &["config"]);
    assert_eq!(code, Some(0));
    assert!(
        out.contains("backend   (not set)") && out.contains("keys saved for: none"),
        "{out}"
    );
    let (code, stderr, out) = dirs.run(&[], &["config", "set", "backend", "docker"]);
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(out, "default backend: docker\n");
    let (code, _, _) = dirs.run(&[], &["config", "set", "provider", "openrouter"]);
    assert_eq!(code, Some(0));
    let (_, _, out) = dirs.run(&[], &["config"]);
    assert!(
        out.contains("backend   docker") && out.contains("provider  openrouter"),
        "{out}"
    );
    let text = std::fs::read_to_string(dirs.state().join("agent/settings.json")).unwrap();
    assert!(text.contains(r#""backend": "docker""#), "{text}");

    // Refused: an unknown backend, the codex opt-in as a default.
    let (code, stderr, _) = dirs.run(&[], &["config", "set", "backend", "qemu"]);
    assert_eq!(code, Some(1));
    assert!(stderr.contains("unknown backend"), "{stderr}");
    let (code, stderr, _) = dirs.run(&[], &["config", "set", "provider", "codex"]);
    assert_eq!(code, Some(1));
    assert!(stderr.contains("cannot be a default"), "{stderr}");

    let (code, _, _) = dirs.run(&[], &["config", "unset", "backend"]);
    assert_eq!(code, Some(0));
    let (_, _, out) = dirs.run(&[], &["config"]);
    assert!(out.contains("backend   (not set)"), "{out}");
}

/// A saved `host_owned` that a start refuses is said with the way out, and that way out
/// (`config unset host-owned`, or `config set host-owned` to a valid set) still works.
#[test]
fn config_repairs_a_refused_saved_host_owned() {
    let dirs = Dirs::new();
    for set in [
        &["unset", "host-owned"][..],
        &["set", "host-owned", "browser"],
    ] {
        dirs.save(
            "settings.json",
            r#"{"host_owned": ["isolation"], "backend": "docker"}"#,
            0o600,
        );
        let (code, stderr, _) = dirs.run(&KEY, &["-p", "hi"]);
        assert_eq!(code, Some(1), "{stderr}");
        assert!(
            stderr.contains("isolation is set only by")
                && stderr.contains("config unset host-owned"),
            "{stderr}"
        );
        let (code, _, _) = dirs.run(&[], &["config"]);
        assert_eq!(code, Some(1));

        let args: Vec<&str> = std::iter::once("config")
            .chain(set.iter().copied())
            .collect();
        let (code, stderr, _) = dirs.run(&[], &args);
        assert_eq!(code, Some(0), "{args:?}: {stderr}");
        let (code, stderr, out) = dirs.run(&[], &["config"]);
        assert_eq!(code, Some(0), "{args:?}: {stderr}");
        assert!(out.contains("backend   docker"), "{out}");
        assert_eq!(out.contains("host-owned  browser"), set.len() == 3, "{out}");
    }
}

#[test]
fn saved_provider_model_and_key_come_after_flags_and_variables() {
    let dirs = Dirs::new();
    dirs.save(
        "settings.json",
        r#"{"provider": "openrouter", "models": {"openrouter": "vendor/saved-model"}}"#,
        0o600,
    );
    dirs.save(
        "credentials.json",
        r#"{"keys": {"openrouter": "or-saved-secret", "anthropic": "ant-saved-secret"}}"#,
        0o600,
    );
    // Nothing given: the saved provider, model and key; said, without the key.
    let (code, stderr, _) = dirs.run(&[], &["-p", "hi"]);
    assert_eq!(code, Some(1), "{stderr}");
    assert!(
        stderr.contains("provider openrouter (saved default)")
            && stderr.contains("model vendor/saved-model")
            && stderr.contains("key saved by /login"),
        "{stderr}"
    );
    // A variable beats the saved setting; the flag beats the variable.
    let env = [("SANDCRAB_AGENT_MODEL", "vendor/env-model")];
    let (_, stderr, _) = dirs.run(&env, &["-p", "hi"]);
    assert!(stderr.contains("model vendor/env-model"), "{stderr}");
    let (_, stderr, _) = dirs.run(&env, &["--model", "vendor/flag-model", "-p", "hi"]);
    assert!(stderr.contains("model vendor/flag-model"), "{stderr}");
    let (_, stderr, _) = dirs.run(&[("SANDCRAB_AGENT_PROVIDER", "anthropic")], &["-p", "hi"]);
    assert!(
        stderr.contains("provider anthropic") && stderr.contains("key saved by /login"),
        "{stderr}"
    );
    // An exported key beats the saved one.
    let (_, stderr, _) = dirs.run(&KEY, &["-p", "hi"]);
    assert!(!stderr.contains("key saved by /login"), "{stderr}");
    for s in ["or-saved-secret", "ant-saved-secret", "sk-ant-test-only"] {
        assert!(!stderr.contains(s), "{stderr}");
    }
}

#[cfg(unix)]
#[test]
fn keys_others_can_read_are_not_used_and_no_key_points_to_login() {
    let dirs = Dirs::new();
    dirs.save(
        "credentials.json",
        r#"{"keys": {"anthropic": "ant-saved-secret"}}"#,
        0o644,
    );
    let (code, stderr, _) = dirs.run(&[], &["-p", "hi"]);
    assert_eq!(code, Some(1), "{stderr}");
    assert!(
        stderr.contains("saved settings are not used") && stderr.contains("chmod 600"),
        "{stderr}"
    );
    // Without a terminal there is no /login prompt: the error says where to save a key.
    assert!(
        stderr.contains("no API key") && stderr.contains("/login"),
        "{stderr}"
    );
    assert!(!stderr.contains("ant-saved-secret"), "{stderr}");
    assert!(!Path::new(&dirs.state().join("agent/settings.json")).exists());
}
