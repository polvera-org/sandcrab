//! Starts the MCP server of `tests/fixtures/mcp-server` (the official TypeScript SDK on
//! Node). Shared by the interop tests; they skip, saying why, when Node or the fixture's
//! `node_modules` is missing.
#![allow(dead_code)]

use std::io::{BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::channel;
use std::time::Duration;

use serde_json::Value;

/// The bearer token the fixture server wants.
pub const TOKEN: &str = "tok-9c2e7d41a6b8f035";

pub fn fixture_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/mcp-server")
}

/// The `node` to run: `SANDCRAB_TEST_NODE`, else the first one on `PATH`.
fn node_binary() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("SANDCRAB_TEST_NODE").filter(|p| !p.is_empty()) {
        return Some(PathBuf::from(p));
    }
    std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths)
            .map(|d| d.join("node"))
            .find(|p| p.is_file())
    })
}

/// Why the interop tests cannot run here, if they cannot.
pub fn unavailable() -> Option<String> {
    if node_binary().is_none() {
        return Some("no `node` on PATH (or set SANDCRAB_TEST_NODE)".into());
    }
    let dir = fixture_dir();
    if !dir.join("node_modules/@modelcontextprotocol/sdk").is_dir() {
        return Some(format!(
            "the fixture's dependencies are not installed: run `npm ci` in {}",
            dir.display()
        ));
    }
    None
}

/// `true` (after printing the reason) when the test must be skipped.
pub fn skip() -> bool {
    match unavailable() {
        Some(why) => {
            eprintln!("SKIPPED: {why}");
            true
        }
        None => false,
    }
}

/// A running fixture server. Killed on drop.
pub struct NodeMcp {
    child: Child,
    pub port: u16,
}

impl NodeMcp {
    /// Start the server with `args` (`--stateless`, `--json`, `--unknown-session 400`,
    /// `--port N`). It checks the bearer token [`TOKEN`].
    pub fn start(args: &[&str]) -> Self {
        let node = node_binary().expect("checked by skip()");
        let mut child = Command::new(node)
            .arg("server.mjs")
            .args(["--token", TOKEN])
            .args(args)
            .current_dir(fixture_dir())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("start node");
        let stdout = child.stdout.take().expect("stdout");
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if let Some(p) = line.strip_prefix("listening ") {
                    let _ = tx.send(p.trim().parse::<u16>().ok());
                }
            }
        });
        let port = rx
            .recv_timeout(Duration::from_secs(20))
            .ok()
            .flatten()
            .expect("the fixture server did not start");
        Self { child, port }
    }

    pub fn url(&self) -> String {
        format!("http://127.0.0.1:{}/mcp", self.port)
    }

    /// Stop the server now (SIGKILL) and wait for it.
    pub fn kill(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }

    /// One request to a control path, by hand: the tests need no HTTP client of their own.
    fn control(&self, method: &str, path: &str) -> Value {
        let mut s = std::net::TcpStream::connect(("127.0.0.1", self.port)).expect("connect");
        write!(
            s,
            "{method} {path} HTTP/1.1\r\nhost: 127.0.0.1\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
        )
        .expect("write");
        let mut answer = String::new();
        s.read_to_string(&mut answer).expect("read");
        let body = answer.split_once("\r\n\r\n").map_or("", |(_, b)| b);
        let start = body.find('{').unwrap_or(0);
        let end = body.rfind('}').map_or(body.len(), |i| i + 1);
        serde_json::from_str(&body[start..end]).unwrap_or(Value::Null)
    }

    /// What the server saw: `initialized`, `deleted`, `cancelled`, `calls`, `sessions`, ...
    pub fn state(&self) -> Value {
        self.control("GET", "/control/state")
    }

    /// Make the server forget every session, as a restart or an expiry would.
    pub fn forget_sessions(&self) {
        self.control("POST", "/control/forget");
    }
}

impl Drop for NodeMcp {
    fn drop(&mut self) {
        self.kill();
    }
}
