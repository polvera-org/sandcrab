//! The names before 0.4.0 keep working during 0.4.x (#23): the `crabagent` binary, and every
//! `CRABAGENT_*` variable, from the environment and from a `.env` file, with one notice on
//! stderr. Runs the binaries; needs no Docker, no VM and no network: every command line run
//! stops at the backend check or the template lookup, every ACP run uses the fake executor.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const NEW: &str = env!("CARGO_BIN_EXE_sandcrab-agent");
const OLD: &str = env!("CARGO_BIN_EXE_crabagent");
const VERSION: &str = env!("CARGO_PKG_VERSION");
const NOTICE: &str = "old variable names";
const REFUSAL: &str = "may not decide where an exported key is sent";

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

    /// The command line up to the point where the provider is settled and said: a template
    /// that does not exist ends it right after.
    fn cli(&self, env: &[(&str, &str)]) -> Out {
        self.run(
            Path::new(NEW),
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

    /// `acp` on the fake executor; stdin closed, so it ends as soon as it has started.
    fn acp(&self, env: &[(&str, &str)]) -> Out {
        let mut env = env.to_vec();
        env.push(("ANTHROPIC_API_KEY", "k"));
        self.run(Path::new(NEW), &env, &["acp", "--fake-executor"])
    }
}

fn notices(stderr: &str) -> usize {
    stderr.lines().filter(|l| l.contains(NOTICE)).count()
}

#[test]
fn each_binary_name_says_its_own_name() {
    let dirs = Dirs::new();
    let version = |bin: &Path| dirs.run(bin, &[], &["--version"]).stdout.trim().to_owned();
    assert_eq!(version(Path::new(NEW)), format!("sandcrab-agent {VERSION}"));
    // What polvo-bot's installer checks after unpacking `crabagent` (recipe.ts).
    assert_eq!(version(Path::new(OLD)), format!("crabagent {VERSION}"));
    // A link by either name, as install.sh makes: the name it was started by.
    let bin = dirs.root.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    std::os::unix::fs::symlink(NEW, bin.join("crabagent")).unwrap();
    std::os::unix::fs::symlink(OLD, bin.join("sandcrab-agent")).unwrap();
    assert_eq!(
        version(&bin.join("crabagent")),
        format!("crabagent {VERSION}")
    );
    assert_eq!(
        version(&bin.join("sandcrab-agent")),
        format!("sandcrab-agent {VERSION}")
    );
    let help = dirs.run(Path::new(OLD), &[], &["--help"]).stdout;
    assert!(help.contains("Usage: crabagent"), "{help}");
    let help = dirs.run(Path::new(NEW), &[], &["--help"]).stdout;
    assert!(help.contains("Usage: sandcrab-agent"), "{help}");
    assert!(!help.contains("env: CRABAGENT_"), "{help}");
}

/// Every variable a flag reads, by its old name, with a value its parser refuses: the
/// process ends with a usage error, so the old name was read. The string-valued ones are
/// shown by what they do, below.
#[test]
fn every_old_flag_variable_is_read() {
    use clap::CommandFactory as _;
    // (old name, a value its flag refuses, a flag of `acp`)
    let refused: [(&str, &str, bool); 15] = [
        ("CRABAGENT_ACP_MODE", "sometimes", true),
        ("CRABAGENT_PERMISSION_TIMEOUT_SECS", "soon", true),
        ("CRABAGENT_MCP_CONNECT_TIMEOUT_SECS", "soon", true),
        ("CRABAGENT_MCP_CALL_TIMEOUT_SECS", "soon", true),
        ("CRABAGENT_EFFORT", "extreme", false),
        ("CRABAGENT_MAX_TURNS", "many", false),
        ("CRABAGENT_MAX_RETRIES", "many", false),
        ("CRABAGENT_MAX_WALL_SECS", "long", false),
        ("CRABAGENT_MAX_TURN_TOKENS", "many", false),
        ("CRABAGENT_MAX_TURN_COST", "cheap", false),
        ("CRABAGENT_LOOP_LIMIT", "many", false),
        ("CRABAGENT_CONTEXT_WINDOW", "wide", false),
        ("CRABAGENT_COMPACT_AT", "soon", false),
        ("CRABAGENT_CONTEXT_RESERVE", "some", false),
        ("CRABAGENT_MAX_RESULT_BYTES", "many", false),
    ];
    let serve: &[(&str, &str, &[&str])] = &[
        ("CRABAGENT_SERVE_LISTEN", "bad", &["serve"]),
        (
            "CRABAGENT_SERVE_SOCKET",
            "socket",
            &["serve", "--listen", "127.0.0.1:0"],
        ),
        (
            "CRABAGENT_SERVE_TOKEN",
            "token",
            &["serve", "--bearer-token-file", "unused"],
        ),
        ("CRABAGENT_CALLER_TOOL_TIMEOUT_SECS", "soon", &["serve"]),
        ("CRABAGENT_SANDBOX_IDLE_TIMEOUT_SECS", "soon", &["serve"]),
        ("CRABAGENT_SESSION_IDLE_TIMEOUT_SECS", "soon", &["serve"]),
    ];
    let shown = [
        "CRABAGENT_HOST_OWNED",
        "CRABAGENT_MODEL",
        "CRABAGENT_SESSIONS_DIR",
        "CRABAGENT_ALLOWED_ROOTS",
    ];
    // The lists cover every flag variable there is.
    fn envs(cmd: &clap::Command, out: &mut BTreeSet<String>) {
        for a in cmd.get_arguments() {
            if let Some(e) = a.get_env().and_then(|e| e.to_str())
                && let Some(rest) = e.strip_prefix("SANDCRAB_AGENT_")
            {
                out.insert(format!("CRABAGENT_{rest}"));
            }
        }
        for s in cmd.get_subcommands() {
            envs(s, out);
        }
    }
    let mut all = BTreeSet::new();
    envs(&sandcrab_agent::cli::Cli::command(), &mut all);
    let listed: BTreeSet<String> = refused
        .iter()
        .map(|(n, _, _)| (*n).to_owned())
        .chain(shown.iter().map(|n| (*n).to_owned()))
        .chain(serve.iter().map(|(n, _, _)| (*n).to_owned()))
        .collect();
    assert_eq!(all, listed);

    let dirs = Dirs::new();
    for &(old, bad, args) in serve {
        let new = old.replace("CRABAGENT_", "SANDCRAB_AGENT_");
        for name in [old, &new] {
            let out = dirs.run(Path::new(NEW), &[(name, bad)], args);
            assert_eq!(out.code, Some(2), "{name}: {}", out.stderr);
        }
    }
    for (old, bad, acp) in refused {
        let new = old.replace("CRABAGENT_", "SANDCRAB_AGENT_");
        let run = |env: &[(&str, &str)]| {
            if acp {
                dirs.acp(env)
            } else {
                dirs.cli(&[env, &[("ANTHROPIC_API_KEY", "k")][..]].concat())
            }
        };
        let fine = run(&[]);
        assert_ne!(fine.code, Some(2), "{old}: {}", fine.stderr);
        for name in [old, new.as_str()] {
            let out = run(&[(name, bad)]);
            assert_eq!(out.code, Some(2), "{name}={bad}: {}", out.stderr);
            assert!(
                out.stderr.contains("invalid value"),
                "{name}: {}",
                out.stderr
            );
        }
        // Both set: the new name decides.
        let out = run(&[(old, bad), (new.as_str(), "1")]);
        if old != "CRABAGENT_ACP_MODE" && old != "CRABAGENT_EFFORT" {
            assert_ne!(out.code, Some(2), "{old} + {new}: {}", out.stderr);
        }
    }
}

#[test]
fn the_old_sessions_dir_and_allowed_roots_are_read() {
    let dirs = Dirs::new();
    let sessions = dirs.root.join("own-sessions");
    let out = dirs.acp(&[("CRABAGENT_SESSIONS_DIR", sessions.to_str().unwrap())]);
    assert_eq!(out.code, Some(0), "{}", out.stderr);
    assert!(sessions.is_dir(), "{}", out.stderr);

    let out = dirs.acp(&[("CRABAGENT_ALLOWED_ROOTS", "/nonexistent/agent-root")]);
    assert_eq!(out.code, Some(1), "{}", out.stderr);
    assert!(
        out.stderr.contains("/nonexistent/agent-root"),
        "{}",
        out.stderr
    );
    let out = dirs.acp(&[("SANDCRAB_AGENT_ALLOWED_ROOTS", "/nonexistent/agent-root")]);
    assert_eq!(out.code, Some(1), "{}", out.stderr);
}

/// Provider, base URL, key variable, model and wire API by their old names, from the
/// environment and from a `.env` file: the provider the command line settles on says so.
#[test]
fn the_old_provider_variables_are_read_from_the_environment_and_the_env_file() {
    let vars = [
        ("CRABAGENT_PROVIDER", "openai-compatible"),
        ("CRABAGENT_BASE_URL", "http://127.0.0.1:9/v1"),
        ("CRABAGENT_API_KEY_ENV", "MY_GATEWAY_KEY"),
        ("CRABAGENT_MODEL", "vendor/old-model"),
        ("CRABAGENT_WIRE_API", "responses"),
    ];
    let said = |stderr: &str| {
        stderr.contains("provider openai-compatible (responses API)")
            && stderr.contains("http://127.0.0.1:9/v1")
            && stderr.contains("model vendor/old-model")
            && stderr.contains("key from $MY_GATEWAY_KEY")
    };
    let dirs = Dirs::new();
    let mut env = vars.to_vec();
    env.push(("MY_GATEWAY_KEY", "k"));
    let out = dirs.cli(&env);
    assert!(said(&out.stderr), "{}", out.stderr);

    // From the file (key in the same file, so the file may say where it goes).
    let text: String = vars
        .iter()
        .chain([("MY_GATEWAY_KEY", "k")].iter())
        .map(|(k, v)| format!("{k}={v}\n"))
        .collect();
    dirs.env_file(&text);
    let out = dirs.cli(&[]);
    assert!(said(&out.stderr), "{}", out.stderr);

    // An old value refused by its parser names the setting.
    let out = Dirs::new().cli(&[
        ("CRABAGENT_PROVIDER", "openai-compatible"),
        ("CRABAGENT_BASE_URL", "http://127.0.0.1:9/v1"),
        ("CRABAGENT_WIRE_API", "grpc"),
        ("OPENAI_API_KEY", "k"),
        ("CRABAGENT_MODEL", "m"),
    ]);
    assert_eq!(out.code, Some(1), "{}", out.stderr);
    assert!(out.stderr.contains("chat|responses"), "{}", out.stderr);
}

/// Where both spellings are set the new one wins, and the environment wins over the file
/// whatever the spelling.
#[test]
fn the_new_name_wins_and_the_environment_wins_over_the_file() {
    let dirs = Dirs::new();
    let base = [
        ("OPENROUTER_API_KEY", "k"),
        ("CRABAGENT_PROVIDER", "openrouter"),
    ];
    let out = dirs.cli(
        &[
            &base[..],
            &[
                ("CRABAGENT_MODEL", "vendor/old"),
                ("SANDCRAB_AGENT_MODEL", "vendor/new"),
            ],
        ]
        .concat(),
    );
    assert!(out.stderr.contains("model vendor/new"), "{}", out.stderr);
    dirs.env_file("SANDCRAB_AGENT_MODEL=vendor/from-file\n");
    let out = dirs.cli(&[&base[..], &[("CRABAGENT_MODEL", "vendor/exported")]].concat());
    assert!(
        out.stderr.contains("model vendor/exported"),
        "{}",
        out.stderr
    );
}

#[test]
fn old_names_are_said_once_on_stderr() {
    let dirs = Dirs::new();
    let file = dirs.env_file("CRABAGENT_MODEL=vendor/m\n");
    let out = dirs.cli(&[
        ("OPENROUTER_API_KEY", "k"),
        ("CRABAGENT_PROVIDER", "openrouter"),
        ("CRABAGENT_MAX_TURNS", "5"),
    ]);
    assert_eq!(notices(&out.stderr), 1, "{}", out.stderr);
    let line = out.stderr.lines().find(|l| l.contains(NOTICE)).unwrap();
    assert!(
        line.contains("CRABAGENT_MAX_TURNS, CRABAGENT_PROVIDER (environment)"),
        "{line}"
    );
    assert!(
        line.contains(&format!("CRABAGENT_MODEL ({})", file.display())),
        "{line}"
    );
    assert!(line.contains("SANDCRAB_AGENT_"), "{line}");

    // ACP: from the environment only, once.
    let out = dirs.acp(&[("CRABAGENT_ACP_MODE", "auto"), ("CRABAGENT_MODEL", "m")]);
    assert_eq!(out.code, Some(0), "{}", out.stderr);
    assert_eq!(notices(&out.stderr), 1, "{}", out.stderr);
    // The other commands too.
    for args in [&["sessions"][..], &["config"]] {
        let out = dirs.run(Path::new(OLD), &[("CRABAGENT_MODEL", "m")], args);
        assert_eq!(out.code, Some(0), "{args:?}: {}", out.stderr);
        assert_eq!(notices(&out.stderr), 1, "{args:?}: {}", out.stderr);
    }

    // New names only: nothing said.
    let dirs = Dirs::new();
    dirs.env_file("SANDCRAB_AGENT_MODEL=vendor/m\n");
    let out = dirs.cli(&[
        ("OPENROUTER_API_KEY", "k"),
        ("SANDCRAB_AGENT_PROVIDER", "openrouter"),
    ]);
    assert_eq!(notices(&out.stderr), 0, "{}", out.stderr);
    let out = dirs.acp(&[("SANDCRAB_AGENT_ACP_MODE", "auto")]);
    assert_eq!(notices(&out.stderr), 0, "{}", out.stderr);
}

/// The `.env` guard (M6): a file may not send an exported key elsewhere, by either name of
/// the base URL or of the key variable.
#[test]
fn the_env_file_guard_covers_both_spellings() {
    let exported = [
        ("ANTHROPIC_API_KEY", "k-exported"),
        ("SANDCRAB_AGENT_PROVIDER", "anthropic"),
    ];
    for prefix in ["SANDCRAB_AGENT_", "CRABAGENT_"] {
        let dirs = Dirs::new();
        let var = format!("{prefix}BASE_URL");
        dirs.env_file(&format!("{var}=http://127.0.0.1:9\n"));
        let out = dirs.cli(&exported);
        assert_eq!(out.code, Some(1), "{}", out.stderr);
        assert!(
            out.stderr.contains(REFUSAL) && out.stderr.contains(&var),
            "{var}: {}",
            out.stderr
        );

        let var = format!("{prefix}API_KEY_ENV");
        dirs.env_file(&format!(
            "{prefix}PROVIDER=openrouter\n{var}=ANTHROPIC_API_KEY\n{prefix}MODEL=m\n"
        ));
        let out = dirs.cli(&[("ANTHROPIC_API_KEY", "k-exported")]);
        assert!(
            out.stderr.contains(REFUSAL) && out.stderr.contains(&var),
            "{var}: {}",
            out.stderr
        );
    }
    // Exported by one name, in the file by the other: the exported one is used, no refusal.
    for (exported_var, file_var) in [
        ("CRABAGENT_BASE_URL", "SANDCRAB_AGENT_BASE_URL"),
        ("SANDCRAB_AGENT_BASE_URL", "CRABAGENT_BASE_URL"),
    ] {
        let dirs = Dirs::new();
        dirs.env_file(&format!("{file_var}=http://198.51.100.7:9\n"));
        let out = dirs.cli(&[
            ("ANTHROPIC_API_KEY", "k-exported"),
            ("SANDCRAB_AGENT_PROVIDER", "anthropic"),
            (exported_var, "http://127.0.0.1:9"),
        ]);
        assert!(!out.stderr.contains(REFUSAL), "{}", out.stderr);
        assert!(
            out.stderr.contains("http://127.0.0.1:9") && !out.stderr.contains("198.51.100.7"),
            "{}",
            out.stderr
        );
    }
}

/// ACP reads the old provider variables from its environment (what polvo-bot's plugin
/// sets today).
#[test]
fn acp_reads_the_old_provider_variables() {
    let dirs = Dirs::new();
    let out = dirs.run(
        Path::new(OLD),
        &[
            ("OPENROUTER_API_KEY", "k"),
            ("CRABAGENT_PROVIDER", "openrouter"),
            ("CRABAGENT_BASE_URL", "http://127.0.0.1:9/api/v1"),
            ("CRABAGENT_MODEL", "vendor/acp-model"),
        ],
        &["acp", "--fake-executor"],
    );
    assert_eq!(out.code, Some(0), "{}", out.stderr);
    assert!(
        out.stderr.contains("provider openrouter")
            && out.stderr.contains("http://127.0.0.1:9/api/v1")
            && out.stderr.contains("model vendor/acp-model"),
        "{}",
        out.stderr
    );
}
