//! Ctrl-C in the REPL interrupts the running turn (#82). The REPL runs in a pseudo-terminal
//! as a real user has it: the signal handlers are installed the way `main` installs them, the
//! line editor owns the terminal between turns, and the interrupt is a real Ctrl-C byte typed
//! into the terminal (the kernel turns it into `SIGINT`) or a `SIGINT` sent to the process,
//! never `Interrupt::trigger()`.
//!
//! The REPL process is this test binary run again with [`CHILD`] set: [`repl_child`] starts
//! the session on core's fake backend and a scripted model whose `bash` call runs until it is
//! cancelled. No network, no API key, no sandbox.
#![cfg(unix)]

use std::io::{Read, Write};
use std::os::fd::OwnedFd;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use sandcrab_agent::interrupt::Interrupt;
use sandcrab_agent::llm::fake::{ScriptedLlm, reply, text, tool_use};
use sandcrab_agent::session::{SessionOptions, run_session};
use sandcrab_core::testing::{FakeBackend, FakeEvent};
use sandcrab_sdk::Sandcrab;
use serde_json::json;

/// Set in the REPL process: the directory it works in.
const CHILD: &str = "SANDCRAB_AGENT_PTY_CHILD";
/// Set in the REPL process: how many model requests the test makes (one per typed task).
const CHILD_REQUESTS: &str = "SANDCRAB_AGENT_PTY_CHILD_REQUESTS";
/// One bound for a whole test, generous for slow CI runners. Nothing waits on a fixed delay:
/// every step waits for output, and only a REPL that never shows it runs into this.
const DEADLINE: Duration = Duration::from_secs(120);
const PROMPT: &str = "crab› ";
/// Printed by the REPL process once the `bash` call runs in the (fake) sandbox.
const RUNNING: &str = "[pty-test] bash running";
/// Printed by the REPL process once the sandbox was asked to cancel that call.
const CANCELLED: &str = "[pty-test] bash cancelled";
/// The task typed for the long call.
const TASK: &str = "run the long command";
/// Typed, then dropped with Ctrl-C: the model never sees it.
const DROPPED: &str = "half typed";

/// How the test interrupts the turn.
#[derive(Debug, Clone, Copy)]
enum How {
    /// Ctrl-C typed into the terminal.
    CtrlC,
    /// `kill -INT <pid>`.
    Sigint,
}

#[test]
fn ctrl_c_typed_in_the_terminal_interrupts_a_running_tool_call() {
    interrupt_a_turn(How::CtrlC);
}

#[test]
fn sigint_to_the_process_interrupts_a_running_tool_call() {
    interrupt_a_turn(How::Sigint);
}

/// Ctrl-C while a line is being edited is the line editor's, as before: the line is dropped,
/// a fresh prompt comes, and nothing is left pending that would stop the next turn.
#[test]
fn ctrl_c_while_editing_a_line_drops_the_line_and_the_next_turn_runs() {
    let dir = tempfile::tempdir().unwrap();
    let mut repl = Repl::start(dir.path(), 1);
    let at = repl.ready();
    let at = repl.type_keys(DROPPED, at);
    repl.write(&[0x03]);
    repl.wait_for(PROMPT, at);
    run_and_interrupt(&mut repl, How::CtrlC);
}

/// At an idle prompt the first Ctrl-C says how to leave, the second one leaves (a session
/// that only Ctrl-Z could stop was reported on the Mac, 2026-12-09). Ctrl-C that throws
/// away typed text only clears the line, however often: it neither warns nor counts.
#[test]
fn ctrl_c_twice_at_an_idle_prompt_quits() {
    let dir = tempfile::tempdir().unwrap();
    let mut repl = Repl::start(dir.path(), 0);
    let mut at = repl.ready();
    for _ in 0..2 {
        at = repl.type_keys(DROPPED, at);
        repl.write(&[0x03]);
        at = repl.wait_for(PROMPT, at);
    }
    assert!(
        !repl.output().contains("press Ctrl-C again"),
        "{}",
        repl.output()
    );
    assert!(
        repl.child.try_wait().unwrap().is_none(),
        "{}",
        repl.output()
    );
    repl.write(&[0x03]);
    let at = repl.wait_for("press Ctrl-C again", at);
    repl.wait_for(PROMPT, at);
    repl.write(&[0x03]);
    let status = repl.exit();
    assert!(
        status.success(),
        "the REPL exited with {status}:\n{}",
        repl.output()
    );
}

fn interrupt_a_turn(how: How) {
    let dir = tempfile::tempdir().unwrap();
    let mut repl = Repl::start(dir.path(), 1);
    repl.ready();
    run_and_interrupt(&mut repl, how);
}

/// Start the long call, interrupt it, see the prompt again, and leave with `/exit`.
fn run_and_interrupt(repl: &mut Repl, how: How) {
    let at = repl.output().len();
    repl.type_line(TASK);
    let at = repl.wait_for(RUNNING, at);
    match how {
        How::CtrlC => repl.write(&[0x03]),
        How::Sigint => repl.signal("INT"),
    }
    let at = repl.wait_for("interrupted", at);
    repl.wait_for(PROMPT, at);
    // The call was stopped in the sandbox, not left running behind the prompt.
    repl.wait_for(CANCELLED, 0);
    // The session is still alive and ends normally.
    repl.type_line("/exit");
    let status = repl.exit();
    assert!(
        status.success(),
        "the REPL exited with {status}:\n{}",
        repl.output()
    );
}

/// The REPL in a pseudo-terminal, and everything it printed.
struct Repl {
    child: std::process::Child,
    pty: std::fs::File,
    out: Arc<(Mutex<String>, Condvar)>,
    deadline: Instant,
}

impl Repl {
    /// `requests`: the model requests the session is expected to make.
    fn start(dir: &Path, requests: usize) -> Self {
        let (pty, pts) = pty_process::blocking::open().unwrap();
        pty.resize(pty_process::Size::new(40, 200)).unwrap();
        let exe = std::env::current_exe().unwrap();
        // The child process is a session leader with the terminal as its controlling one,
        // in the foreground: a typed Ctrl-C reaches it as SIGINT.
        let child = pty_process::blocking::Command::new(exe)
            .args(["repl_child", "--exact", "--nocapture", "--test-threads=1"])
            .env(CHILD, dir)
            .env(CHILD_REQUESTS, requests.to_string())
            .env("TERM", "xterm-256color")
            .env_remove("RUST_LOG")
            .spawn(pts)
            .unwrap();
        let pty = std::fs::File::from(OwnedFd::from(pty));
        let out: Arc<(Mutex<String>, Condvar)> = Arc::default();
        let (mut reader, sink) = (pty.try_clone().unwrap(), out.clone());
        std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            // Ends with an error (EIO on Linux) once the child is gone.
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

    /// Wait until `needle` appears at or after byte `from` of the output; the offset just
    /// past it.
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
                panic!("`{needle}` not seen within {DEADLINE:?}; the REPL printed:\n{seen}");
            }
            out = seen.wait_timeout(out, left).unwrap().0;
        }
    }

    fn write(&mut self, bytes: &[u8]) {
        self.pty.write_all(bytes).unwrap();
        self.pty.flush().unwrap();
    }

    /// The prompt, once the sandbox banner is out: the banner comes while the prompt is up
    /// and redraws the line, so typing waits for it. The offset past the prompt.
    fn ready(&mut self) -> usize {
        let at = self.wait_for("session ", 0);
        self.wait_for(PROMPT, at)
    }

    fn type_line(&mut self, line: &str) {
        let at = self.output().len();
        self.type_keys(line, at);
        self.write(b"\r");
    }

    /// One key at a time, each after the echo of the one before, as a person types. With its
    /// external printer on, rustyline 17 waits on the terminal for every key, so the rest of
    /// keys written at once would sit unread in its buffer.
    /// The offset past the last echo, looked for from `at` on.
    fn type_keys(&mut self, keys: &str, mut at: usize) -> usize {
        for c in keys.chars() {
            self.write(c.to_string().as_bytes());
            at = self.wait_for(&c.to_string(), at);
        }
        at
    }

    fn signal(&self, name: &str) {
        let status = std::process::Command::new("kill")
            .arg(format!("-{name}"))
            .arg(self.child.id().to_string())
            .status()
            .unwrap();
        assert!(status.success(), "kill -{name} failed");
    }

    fn exit(&mut self) -> std::process::ExitStatus {
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status;
            }
            if Instant::now() >= self.deadline {
                let _ = self.child.kill();
                panic!(
                    "the REPL did not exit within {DEADLINE:?}; it printed:\n{}",
                    self.output()
                );
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Repl {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// The REPL process (only with [`CHILD`] set; a no-op otherwise). Installs the signal
/// handlers, then runs the session, in the order `sandcrab-agent` does.
#[test]
fn repl_child() {
    let Some(dir) = std::env::var_os(CHILD) else {
        return;
    };
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(child_session(Path::new(&dir)));
}

async fn child_session(root: &Path) {
    let t = root.join("templates/base");
    std::fs::create_dir_all(&t).unwrap();
    std::fs::write(t.join("Dockerfile"), "FROM scratch\n").unwrap();
    std::fs::write(
        t.join("sandcrab.toml"),
        "[template]\nname = \"base\"\nversion = \"0.1.0\"\nimage = \"sandcrab/base:0.1.0\"\n\
         [resources]\nvcpu = 1\nmemory_mb = 512\ndisk_mb = 2048\n",
    )
    .unwrap();
    let backend = FakeBackend::shared_kernel();
    let sc = Sandcrab::builder()
        .state_dir(root.join("state"))
        .templates_dir(root.join("templates"))
        .backend(backend.clone())
        .build()
        .unwrap();
    // A `bash` call that runs (for ten minutes) until it is cancelled.
    let llm = Arc::new(ScriptedLlm::new(vec![reply(
        vec![
            text("running it"),
            tool_use(
                "toolu_long",
                "bash",
                json!({"command": "sleep:600000:long"}),
            ),
        ],
        "tool_use",
    )]));
    tokio::spawn(report_the_call(backend));

    let intr = Interrupt::install();
    let opts = SessionOptions {
        template: "base".into(),
        max_turns: 3,
        ..SessionOptions::default()
    };
    let report = run_session(&sc, llm.clone(), opts, &intr).await.unwrap();
    sc.shutdown().await.unwrap();
    assert_eq!(report.exit_code, 0);
    // As many requests as the test said it runs tasks (one, or none when it only types
    // Ctrl-C at the prompt), with the task as typed and nothing of a line dropped with Ctrl-C.
    let expected: usize = std::env::var(CHILD_REQUESTS)
        .expect("set by Repl::start")
        .parse()
        .unwrap();
    let sent = serde_json::to_string(&llm.requests()).unwrap();
    assert_eq!(llm.requests().len(), expected, "{sent}");
    if expected > 0 {
        assert!(sent.contains(TASK), "{sent}");
    }
    assert!(!sent.contains(DROPPED), "{sent}");
}

/// Print [`RUNNING`] once the sandbox runs the `bash` program, [`CANCELLED`] once it was
/// asked to cancel it.
async fn report_the_call(backend: FakeBackend) {
    let mut said_running = false;
    loop {
        let mock = backend.events().into_iter().find_map(|e| match e {
            FakeEvent::Spawned(id) => backend.mock_of(id),
            FakeEvent::Destroyed(_) => None,
        });
        if let Some(mock) = mock {
            if !said_running && mock.processes.live() == 1 {
                said_running = true;
                println!("{RUNNING}");
            }
            if mock.processes.cancels.load(Ordering::SeqCst) > 0 {
                println!("{CANCELLED}");
                return;
            }
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}
