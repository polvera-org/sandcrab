//! The start-up model picker (#91), through the real binary: a provider with no default model
//! and no model chosen anywhere asks on a terminal, errors as ever without one, and never sends
//! the key to an address a `.env` file chose. A fake provider on loopback counts what reaches
//! it. No Docker, no VM, no network: every run stops at the backend check, after the picker.
#![cfg(unix)]

use std::io::{Read, Write};
use std::net::TcpListener;
use std::os::fd::OwnedFd;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_sandcrab-agent");
const KEY: &str = "sk-or-start-model-test";
const DEADLINE: Duration = Duration::from_secs(60);

/// A provider on loopback that answers every request with a model list and records the
/// request heads.
struct Fake {
    url: String,
    seen: Arc<Mutex<Vec<String>>>,
}

impl Fake {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let seen: Arc<Mutex<Vec<String>>> = Arc::default();
        let log = seen.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut s) = stream else { break };
                let mut buf = [0u8; 4096];
                let n = s.read(&mut buf).unwrap_or(0);
                log.lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(&buf[..n]).into_owned());
                let body = r#"{"data":[{"id":"a/alpha"},{"id":"b/beta"}]}"#;
                let _ = write!(
                    s,
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\
                     connection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        Self { url, seen }
    }

    fn requests(&self) -> Vec<String> {
        self.seen.lock().unwrap().clone()
    }
}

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

    fn work(&self) -> PathBuf {
        self.root.join("work")
    }

    fn settings(&self) -> String {
        std::fs::read_to_string(self.root.join("state/agent/settings.json")).unwrap_or_default()
    }

    /// The command line with only the variables given: openrouter, its key exported, no
    /// model, and no `crabd`, so that every backend stops at its check.
    fn command(&self, extra_env: &[(&str, &str)]) -> Command {
        let mut c = Command::new(BIN);
        c.env_clear()
            .env("SANDCRAB_HOME", self.root.join("state"))
            .env("HOME", &self.root)
            .env("SANDCRAB_CRABD", self.root.join("no-crabd"))
            .env("OPENROUTER_API_KEY", KEY)
            .envs(extra_env.iter().copied())
            .current_dir(self.work())
            .args(["--provider", "openrouter"]);
        c
    }
}

/// Without a terminal nothing is asked and the error is the one it always was; nothing is sent.
#[test]
fn without_a_terminal_the_error_is_unchanged_and_nothing_is_sent() {
    let fake = Fake::start();
    let dirs = Dirs::new();
    let out = dirs
        .command(&[("SANDCRAB_AGENT_BASE_URL", &fake.url)])
        .args(["-p", "hi"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains("provider openrouter has no default model"),
        "{stderr}"
    );
    assert!(!stderr.contains("pick one"), "{stderr}");
    assert!(fake.requests().is_empty(), "{:?}", fake.requests());
}

/// On a terminal the picker lists the provider's models with the key, saves the pick, and the
/// start goes on (here to the backend check, which stops it).
#[test]
fn on_a_terminal_the_picker_asks_and_saves_the_choice() {
    let fake = Fake::start();
    let dirs = Dirs::new();
    let mut t = Term::start(dirs.command(&[("SANDCRAB_AGENT_BASE_URL", &fake.url)]));
    let at = t.wait_for("filter the list", 0);
    t.write(b"\r");
    let at = t.wait_for("model (number or id", at);
    // One key at a time, as a person types: the line editor drops the rest of a burst.
    t.write(b"1");
    let at = t.wait_for("1", at);
    t.write(b"\r");
    t.wait_for("is not ready", at);
    let status = t.exit();
    assert_eq!(status.code(), Some(1), "{}", t.output());
    assert!(
        t.output().contains(&format!("at {}", fake.url)),
        "{}",
        t.output()
    );
    let reqs = fake.requests();
    assert_eq!(reqs.len(), 1, "{reqs:?}");
    assert!(reqs[0].starts_with("GET /models "), "{reqs:?}");
    assert!(
        reqs[0]
            .to_ascii_lowercase()
            .contains(&format!("authorization: bearer {KEY}")),
        "{reqs:?}"
    );
    assert!(dirs.settings().contains("a/alpha"), "{}", dirs.settings());
}

/// A `.env` file does not decide where an exported key goes, the model list included: the
/// refusal comes before the picker, and nothing reaches the address the file named.
#[test]
fn a_dot_env_base_url_gets_neither_the_key_nor_a_picker() {
    let fake = Fake::start();
    let dirs = Dirs::new();
    std::fs::write(
        dirs.work().join(".env"),
        format!("SANDCRAB_AGENT_BASE_URL={}\n", fake.url),
    )
    .unwrap();
    let mut t = Term::start(dirs.command(&[]));
    let status = t.exit();
    let out = t.output();
    assert_eq!(status.code(), Some(1), "{out}");
    assert!(
        out.contains("may not decide where an exported key"),
        "{out}"
    );
    assert!(!out.contains("pick one"), "{out}");
    assert!(fake.requests().is_empty(), "{:?}", fake.requests());
}

/// The binary in a pseudo-terminal, and everything it printed.
struct Term {
    child: std::process::Child,
    pty: std::fs::File,
    out: Arc<(Mutex<String>, Condvar)>,
    deadline: Instant,
}

impl Term {
    fn start(cmd: Command) -> Self {
        let (pty, pts) = pty_process::blocking::open().unwrap();
        pty.resize(pty_process::Size::new(40, 200)).unwrap();
        let cmd = pty_process::blocking::Command::from(cmd);
        let child = cmd.env("TERM", "xterm-256color").spawn(pts).unwrap();
        let pty = std::fs::File::from(OwnedFd::from(pty));
        let out: Arc<(Mutex<String>, Condvar)> = Arc::default();
        let (mut reader, sink) = (pty.try_clone().unwrap(), out.clone());
        std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            while let Ok(n) = reader.read(&mut buf) {
                if n == 0 {
                    break;
                }
                let (text, seen) = &*sink;
                text.lock()
                    .unwrap()
                    .push_str(&String::from_utf8_lossy(&buf[..n]));
                seen.notify_all();
            }
        });
        Self {
            child,
            pty,
            out,
            deadline: Instant::now() + DEADLINE,
        }
    }

    fn output(&self) -> String {
        self.out.0.lock().unwrap().clone()
    }

    fn wait_for(&mut self, needle: &str, from: usize) -> usize {
        let (text, seen) = &*self.out;
        let mut out = text.lock().unwrap();
        loop {
            if let Some(i) = out.get(from..).and_then(|s| s.find(needle)) {
                return from + i + needle.len();
            }
            let left = self.deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                let seen = out.clone();
                drop(out);
                let _ = self.child.kill();
                panic!("`{needle}` not seen within {DEADLINE:?}; it printed:\n{seen}");
            }
            out = seen.wait_timeout(out, left).unwrap().0;
        }
    }

    fn write(&mut self, bytes: &[u8]) {
        self.pty.write_all(bytes).unwrap();
        self.pty.flush().unwrap();
    }

    fn exit(&mut self) -> std::process::ExitStatus {
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status;
            }
            if Instant::now() > self.deadline {
                let _ = self.child.kill();
                panic!("did not exit; it printed:\n{}", self.output());
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}
