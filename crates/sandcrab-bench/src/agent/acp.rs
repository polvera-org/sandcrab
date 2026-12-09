//! `sandcrab-agent acp --host-sandbox` driven over its stdin and stdout, as a host program
//! drives it: the tools run in the agent's own process, so no backend is needed and the
//! same run works on Linux and on macOS.

use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context as _, bail};
use serde_json::{Value, json};

/// How long one ACP answer may take (a whole scripted turn on a slow host included).
const WAIT: Duration = Duration::from_secs(120);

/// Where the agent runs: its working directory and its private state.
#[derive(Debug, Clone)]
pub struct Place {
    pub work: PathBuf,
    pub home: PathBuf,
}

impl Place {
    /// `root/work` (the session's directory) and `root/home` (HOME and the state root, so
    /// that no saved key or setting of the operator is read).
    pub fn new(root: &Path) -> std::io::Result<Self> {
        let (work, home) = (root.join("work"), root.join("home"));
        std::fs::create_dir_all(&work)?;
        std::fs::create_dir_all(&home)?;
        Ok(Self {
            work: std::fs::canonicalize(work)?,
            home: std::fs::canonicalize(home)?,
        })
    }
}

/// The environment of a measured agent: nothing inherited but `PATH`.
pub fn command(bin: &Path, place: &Place, model_url: &str) -> Command {
    let mut cmd = Command::new(bin);
    cmd.env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", &place.home)
        .env("SANDCRAB_HOME", place.home.join("sandcrab"))
        .env("TMPDIR", &place.home)
        .env("ANTHROPIC_BASE_URL", model_url)
        .env("ANTHROPIC_API_KEY", "bench-not-a-key")
        .env("SANDCRAB_AGENT_ACP_MODE", "auto")
        // A 0.3.x `crabagent` knows only the old name (0.4.x reads both, and says so).
        .env("CRABAGENT_ACP_MODE", "auto")
        .current_dir(&place.work)
        .args(["acp", "--host-sandbox"]);
    cmd
}

/// A running agent.
pub struct Agent {
    child: Child,
    stdin: Option<ChildStdin>,
    rx: Receiver<Value>,
    stderr: Arc<Mutex<String>>,
    next_id: u64,
}

impl Agent {
    pub fn spawn(mut cmd: Command) -> anyhow::Result<Self> {
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd.spawn().context("start the agent")?;
        let stdout = child.stdout.take().context("stdout")?;
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                let v = serde_json::from_str::<Value>(&line)
                    .unwrap_or_else(|_| json!({"not_json": line}));
                if tx.send(v).is_err() {
                    break;
                }
            }
        });
        let stderr: Arc<Mutex<String>> = Arc::default();
        let (sink, mut err) = (stderr.clone(), child.stderr.take().context("stderr")?);
        std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            while let Ok(n) = err.read(&mut buf) {
                if n == 0 {
                    break;
                }
                sink.lock()
                    .expect("lock")
                    .push_str(&String::from_utf8_lossy(&buf[..n]));
            }
        });
        Ok(Self {
            stdin: child.stdin.take(),
            child,
            rx,
            stderr,
            next_id: 0,
        })
    }

    #[must_use]
    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    fn send(&mut self, v: &Value) -> anyhow::Result<()> {
        let stdin = self.stdin.as_mut().context("stdin is closed")?;
        stdin.write_all(v.to_string().as_bytes())?;
        stdin.write_all(b"\n")?;
        stdin.flush()?;
        Ok(())
    }

    /// Send a request and wait for its answer, granting any permission asked meanwhile.
    pub fn call(&mut self, method: &str, params: Value) -> anyhow::Result<Value> {
        self.next_id += 1;
        let id = self.next_id;
        self.send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))?;
        let deadline = Instant::now() + WAIT;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let Ok(v) = self.rx.recv_timeout(left) else {
                bail!(
                    "no answer to {method} within {WAIT:?}; stderr:\n{}",
                    self.stderr()
                );
            };
            if v["method"] == "session/request_permission" {
                let grant = allow_option(&v["params"]);
                self.send(&json!({"jsonrpc": "2.0", "id": v["id"], "result": grant}))?;
                continue;
            }
            if v.get("method").is_none() && v["id"] == id {
                if let Some(e) = v.get("error") {
                    bail!("{method} failed: {e}");
                }
                return Ok(v["result"].clone());
            }
        }
    }

    pub fn initialize(&mut self) -> anyhow::Result<Value> {
        self.call(
            "initialize",
            json!({
                "protocolVersion": 1,
                "clientCapabilities": {"fs": {"readTextFile": false, "writeTextFile": false}, "terminal": false},
                "clientInfo": {"name": "sandcrab-bench", "version": env!("CARGO_PKG_VERSION")},
            }),
        )
    }

    pub fn new_session(&mut self, cwd: &Path, mcp: Vec<Value>) -> anyhow::Result<String> {
        let r = self.call(
            "session/new",
            json!({"cwd": cwd.display().to_string(), "mcpServers": mcp}),
        )?;
        r["sessionId"]
            .as_str()
            .map(str::to_owned)
            .context("session/new gave no sessionId")
    }

    /// One prompt, to the end of its turn. Fails unless the turn ended normally.
    pub fn prompt(&mut self, session: &str, text: &str) -> anyhow::Result<()> {
        let r = self.call(
            "session/prompt",
            json!({"sessionId": session, "prompt": [{"type": "text", "text": text}]}),
        )?;
        if r["stopReason"] != "end_turn" {
            bail!("the turn ended with {r}; stderr:\n{}", self.stderr());
        }
        Ok(())
    }

    #[must_use]
    pub fn stderr(&self) -> String {
        self.stderr.lock().expect("lock").clone()
    }

    /// Close stdin and wait for the process to exit (killed after a bound).
    pub fn close(mut self) -> anyhow::Result<()> {
        drop(self.stdin.take());
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if self.child.try_wait()?.is_some() {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        bail!("the agent did not exit within 10 s of stdin closing")
    }
}

impl Drop for Agent {
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(None)) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

/// The answer granting a permission request: its first "allow" option.
fn allow_option(params: &Value) -> Value {
    let id = params["options"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|o| o["kind"].as_str().is_some_and(|k| k.starts_with("allow")))
        .and_then(|o| o["optionId"].as_str())
        .unwrap_or("allow");
    json!({"outcome": {"outcome": "selected", "optionId": id}})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grants_with_the_first_allow_option() {
        let p = json!({"options": [
            {"optionId": "no", "kind": "reject_once"},
            {"optionId": "always", "kind": "allow_always"},
            {"optionId": "once", "kind": "allow_once"},
        ]});
        assert_eq!(allow_option(&p)["outcome"]["optionId"], "always");
    }
}
