//! The agent's names (#140): `crab`, and `sandcrab-agent`, its name in 0.4.x, kept as an alias
//! binary during 0.5.x with one line on stderr. The variables keep their `SANDCRAB_AGENT_*`
//! names under both. The names before 0.4.0 are gone: there is no `crabagent` binary, and a
//! `CRABAGENT_*` variable, from the environment or from a `.env` file, is not read; one line
//! on stderr says so and names the variable to use. Runs the binaries; needs no Docker, no VM
//! and no network: every command line run stops at the backend check or the template lookup,
//! every ACP run uses the fake executor.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const NEW: &str = env!("CARGO_BIN_EXE_crab");
const OLD: &str = env!("CARGO_BIN_EXE_sandcrab-agent");
const VERSION: &str = env!("CARGO_PKG_VERSION");
/// The line said when the process was started by its old name.
const OLD_NAME_NOTICE: &str = "sandcrab-agent is now crab";
/// The line said when removed variables are set.
const REMOVED_NOTICE: &str = "CRABAGENT_* variables are no longer read";

struct Dirs {
    _tmp: tempfile::TempDir,
    root: PathBuf,
}

struct Out {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

impl Dirs {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        std::fs::create_dir_all(root.join("work/.git")).unwrap();
        std::fs::create_dir_all(root.join("state")).unwrap();
        Self { _tmp: tmp, root }
    }

    fn env_file(&self, text: &str) -> PathBuf {
        let path = self.root.join("work/.env");
        std::fs::write(&path, text).unwrap();
        path
    }

    /// `bin args` with exactly `env` (nothing inherited), stdin closed.
    fn run(&self, bin: &Path, env: &[(&str, &str)], args: &[&str]) -> Out {
        let out = Command::new(bin)
            .env_clear()
            .env("SANDCRAB_HOME", self.root.join("state"))
            .env("HOME", &self.root)
            // No `crabd` here: every backend stops at its check, whatever the host has.
            .env("SANDCRAB_CRABD", self.root.join("no-crabd"))
            .envs(env.iter().copied())
            .current_dir(self.root.join("work"))
            .args(args)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        Out {
            code: out.status.code(),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        }
    }

    /// The command line of `bin` up to the point where the provider is settled and said: a
    /// template that does not exist ends it right after.
    fn cli_of(&self, bin: &str, env: &[(&str, &str)]) -> Out {
        self.run(
            Path::new(bin),
            env,
            &[
                "--backend",
                "docker",
                "--template",
                "no-such-template-for-this-test",
                "-p",
                "hi",
            ],
        )
    }

    fn cli(&self, env: &[(&str, &str)]) -> Out {
        self.cli_of(NEW, env)
    }

    /// `acp` of `bin` on the fake executor; stdin closed, so it ends as soon as it has
    /// started.
    fn acp_of(&self, bin: &str, env: &[(&str, &str)]) -> Out {
        let mut env = env.to_vec();
        env.push(("ANTHROPIC_API_KEY", "k"));
        self.run(Path::new(bin), &env, &["acp", "--fake-executor"])
    }
}

fn count(stderr: &str, notice: &str) -> usize {
    stderr.lines().filter(|l| l.contains(notice)).count()
}

#[test]
fn each_binary_name_says_its_own_name() {
    let dirs = Dirs::new();
    let version = |bin: &Path| dirs.run(bin, &[], &["--version"]);
    let out = version(Path::new(NEW));
    assert_eq!(out.stdout.trim(), format!("crab {VERSION}"));
    assert_eq!(count(&out.stderr, OLD_NAME_NOTICE), 0, "{}", out.stderr);
    // What an installer that pinned the 0.4.x name checks after unpacking: stdout unchanged,
    // the new name said once on stderr.
    let out = version(Path::new(OLD));
    assert_eq!(out.stdout.trim(), format!("sandcrab-agent {VERSION}"));
    assert_eq!(count(&out.stderr, OLD_NAME_NOTICE), 1, "{}", out.stderr);
    assert_eq!(out.stderr.lines().count(), 1, "{}", out.stderr);
    // A link by either name, as install.sh makes: the name it was started by. `crabagent`,
    // the name before 0.4.0, is no longer one of them.
    let bin = dirs.root.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    std::os::unix::fs::symlink(NEW, bin.join("sandcrab-agent")).unwrap();
    std::os::unix::fs::symlink(OLD, bin.join("crab")).unwrap();
    std::os::unix::fs::symlink(NEW, bin.join("crabagent")).unwrap();
    let out = version(&bin.join("sandcrab-agent"));
    assert_eq!(out.stdout.trim(), format!("sandcrab-agent {VERSION}"));
    assert_eq!(count(&out.stderr, OLD_NAME_NOTICE), 1, "{}", out.stderr);
    let out = version(&bin.join("crab"));
    assert_eq!(out.stdout.trim(), format!("crab {VERSION}"));
    assert_eq!(count(&out.stderr, OLD_NAME_NOTICE), 0, "{}", out.stderr);
    let out = version(&bin.join("crabagent"));
    assert_eq!(out.stdout.trim(), format!("crab {VERSION}"));

    let help = dirs.run(Path::new(OLD), &[], &["--help"]).stdout;
    assert!(help.contains("Usage: sandcrab-agent"), "{help}");
    let help = dirs.run(Path::new(NEW), &[], &["--help"]).stdout;
    assert!(help.contains("Usage: crab"), "{help}");
    assert!(!help.contains("env: CRABAGENT_"), "{help}");
    assert!(help.contains("env: SANDCRAB_AGENT_"), "{help}");
}

/// `SANDCRAB_AGENT_*` variables work under both names; the old name adds its one line, once.
#[test]
fn the_variables_keep_their_names_under_both_binaries() {
    let env = [
        ("OPENROUTER_API_KEY", "k"),
        ("SANDCRAB_AGENT_PROVIDER", "openrouter"),
        ("SANDCRAB_AGENT_MODEL", "vendor/the-model"),
    ];
    for (bin, notices) in [(NEW, 0), (OLD, 1)] {
        let dirs = Dirs::new();
        let out = dirs.cli_of(bin, &env);
        assert!(
            out.stderr.contains("provider openrouter")
                && out.stderr.contains("model vendor/the-model"),
            "{bin}: {}",
            out.stderr
        );
        assert_eq!(
            count(&out.stderr, OLD_NAME_NOTICE),
            notices,
            "{}",
            out.stderr
        );
        assert_eq!(count(&out.stderr, REMOVED_NOTICE), 0, "{}", out.stderr);
        // The stderr prefix is the new name under both.
        assert!(out.stderr.contains("crab: "), "{bin}: {}", out.stderr);
        assert!(!out.stderr.contains("sandcrab-agent: "), "{}", out.stderr);

        let out = dirs.acp_of(
            bin,
            &[
                ("OPENROUTER_API_KEY", "k"),
                ("SANDCRAB_AGENT_PROVIDER", "openrouter"),
                ("SANDCRAB_AGENT_MODEL", "vendor/acp-model"),
            ],
        );
        assert_eq!(out.code, Some(0), "{bin}: {}", out.stderr);
        assert!(
            out.stderr.contains("provider openrouter")
                && out.stderr.contains("model vendor/acp-model"),
            "{}",
            out.stderr
        );
        assert_eq!(
            count(&out.stderr, OLD_NAME_NOTICE),
            notices,
            "{}",
            out.stderr
        );
    }
}

/// A `CRABAGENT_*` variable is not read: a value its flag would refuse does not end the
/// process, and a model by that name is not used.
#[test]
fn removed_variables_are_not_read() {
    let dirs = Dirs::new();
    let base = [("ANTHROPIC_API_KEY", "k")];
    for (removed, bad) in [
        ("CRABAGENT_MAX_TURNS", "many"),
        ("CRABAGENT_EFFORT", "extreme"),
        ("CRABAGENT_CONTEXT_WINDOW", "wide"),
    ] {
        let out = dirs.cli(&[&base[..], &[(removed, bad)]].concat());
        assert_ne!(out.code, Some(2), "{removed}: {}", out.stderr);
        assert!(!out.stderr.contains("invalid value"), "{}", out.stderr);
        // Its current name is read.
        let current = removed.replace("CRABAGENT_", "SANDCRAB_AGENT_");
        let out = dirs.cli(&[&base[..], &[(current.as_str(), bad)]].concat());
        assert_eq!(out.code, Some(2), "{current}: {}", out.stderr);
    }
    let out = dirs.acp_of(NEW, &[("CRABAGENT_ACP_MODE", "sometimes")]);
    assert_eq!(out.code, Some(0), "{}", out.stderr);

    let out = dirs.cli(&[
        ("OPENROUTER_API_KEY", "k"),
        ("SANDCRAB_AGENT_PROVIDER", "openrouter"),
        ("SANDCRAB_AGENT_MODEL", "vendor/current"),
        ("CRABAGENT_MODEL", "vendor/removed"),
    ]);
    assert!(
        out.stderr.contains("model vendor/current"),
        "{}",
        out.stderr
    );
    assert!(
        !out.stderr.contains("model vendor/removed"),
        "{}",
        out.stderr
    );

    // From a `.env` file neither.
    let dirs = Dirs::new();
    dirs.env_file("CRABAGENT_PROVIDER=openrouter\nCRABAGENT_MODEL=vendor/removed\n");
    let out = dirs.cli(&[("ANTHROPIC_API_KEY", "k")]);
    assert!(
        !out.stderr.contains("provider openrouter"),
        "{}",
        out.stderr
    );
    assert!(!out.stderr.contains("vendor/removed"), "{}", out.stderr);

    // The sessions directory and allowed roots by the removed names: not read.
    let dirs = Dirs::new();
    let sessions = dirs.root.join("own-sessions");
    let out = dirs.acp_of(
        NEW,
        &[
            ("CRABAGENT_SESSIONS_DIR", sessions.to_str().unwrap()),
            ("CRABAGENT_ALLOWED_ROOTS", "/nonexistent/agent-root"),
        ],
    );
    assert_eq!(out.code, Some(0), "{}", out.stderr);
    assert!(!sessions.exists(), "{}", out.stderr);
}

#[test]
fn removed_names_are_said_once_on_stderr_with_their_current_names() {
    let dirs = Dirs::new();
    let file = dirs.env_file("CRABAGENT_MODEL=vendor/m\n");
    let out = dirs.cli(&[
        ("OPENROUTER_API_KEY", "k"),
        ("SANDCRAB_AGENT_PROVIDER", "openrouter"),
        ("SANDCRAB_AGENT_MODEL", "vendor/m"),
        ("CRABAGENT_PROVIDER", "openrouter"),
        ("CRABAGENT_MAX_TURNS", "5"),
    ]);
    assert_eq!(count(&out.stderr, REMOVED_NOTICE), 1, "{}", out.stderr);
    let line = out
        .stderr
        .lines()
        .find(|l| l.contains(REMOVED_NOTICE))
        .unwrap();
    assert!(line.starts_with("crab: "), "{line}");
    assert!(
        line.contains("CRABAGENT_MAX_TURNS (environment; use SANDCRAB_AGENT_MAX_TURNS)"),
        "{line}"
    );
    assert!(
        line.contains("CRABAGENT_PROVIDER (environment; use SANDCRAB_AGENT_PROVIDER)"),
        "{line}"
    );
    assert!(
        line.contains(&format!(
            "CRABAGENT_MODEL ({}; use SANDCRAB_AGENT_MODEL)",
            file.display()
        )),
        "{line}"
    );

    // ACP: from the environment only, once.
    let out = dirs.acp_of(
        NEW,
        &[("CRABAGENT_ACP_MODE", "auto"), ("CRABAGENT_MODEL", "m")],
    );
    assert_eq!(out.code, Some(0), "{}", out.stderr);
    assert_eq!(count(&out.stderr, REMOVED_NOTICE), 1, "{}", out.stderr);
    // The other commands too, under either name.
    for bin in [NEW, OLD] {
        for args in [&["sessions"][..], &["config"]] {
            let out = dirs.run(Path::new(bin), &[("CRABAGENT_MODEL", "m")], args);
            assert_eq!(out.code, Some(0), "{args:?}: {}", out.stderr);
            assert_eq!(
                count(&out.stderr, REMOVED_NOTICE),
                1,
                "{args:?}: {}",
                out.stderr
            );
        }
    }

    // Current names only: nothing said.
    let dirs = Dirs::new();
    dirs.env_file("SANDCRAB_AGENT_MODEL=vendor/m\n");
    let out = dirs.cli(&[
        ("OPENROUTER_API_KEY", "k"),
        ("SANDCRAB_AGENT_PROVIDER", "openrouter"),
    ]);
    assert_eq!(count(&out.stderr, REMOVED_NOTICE), 0, "{}", out.stderr);
    let out = dirs.acp_of(NEW, &[("SANDCRAB_AGENT_ACP_MODE", "auto")]);
    assert_eq!(count(&out.stderr, REMOVED_NOTICE), 0, "{}", out.stderr);
}

/// The `.env` guard (M6): a file may not send an exported key elsewhere.
#[test]
fn the_env_file_guard_still_holds() {
    const REFUSAL: &str = "may not decide where an exported key is sent";
    let exported = [
        ("ANTHROPIC_API_KEY", "k-exported"),
        ("SANDCRAB_AGENT_PROVIDER", "anthropic"),
    ];
    let dirs = Dirs::new();
    dirs.env_file("SANDCRAB_AGENT_BASE_URL=http://127.0.0.1:9\n");
    let out = dirs.cli(&exported);
    assert_eq!(out.code, Some(1), "{}", out.stderr);
    assert!(
        out.stderr.contains(REFUSAL) && out.stderr.contains("SANDCRAB_AGENT_BASE_URL"),
        "{}",
        out.stderr
    );
    // A removed spelling in the file is not read, so it redirects nothing.
    let dirs = Dirs::new();
    dirs.env_file("CRABAGENT_BASE_URL=http://198.51.100.7:9\n");
    let out = dirs.cli(&exported);
    assert!(!out.stderr.contains(REFUSAL), "{}", out.stderr);
    assert!(!out.stderr.contains("198.51.100.7"), "{}", out.stderr);
}
