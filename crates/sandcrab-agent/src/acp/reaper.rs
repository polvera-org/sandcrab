//! The orphan watcher: what destroys the Docker sandboxes of a `crabagent acp` that was
//! killed.
//!
//! A process that gets SIGKILL (from its host, from the kernel's OOM killer) destroys
//! nothing, and a Docker container does not end with the process that started it: it would
//! stay, with the session's directories mounted read-write and with whatever the model had
//! started in it, until another `crabagent acp` happened to start on the same state root.
//!
//! So `crabagent acp` on the Docker backend starts one small process of its own, once,
//! before its first sandbox: the same binary, as `crabagent reap-on-exit`. The two share a
//! pipe. The agent holds the write end and never writes; the watcher blocks in a read of
//! the other end. When the agent is gone, however it went, the kernel closes its end, the
//! read returns, and the watcher removes the containers that carry the agent's pid and
//! start time in their owner labels ([`sandcrab_sdk::ReapScope::OwnerGone`]), then exits.
//!
//! Why this and not something else:
//! - **A pipe, not a pid that is polled.** The end of the pipe is the end of the process:
//!   no interval, no pid that another process may have by now, and it also holds while the
//!   killed process is still a zombie.
//! - **Not a time-to-live.** A sandbox's time-to-live is kept by the process that started
//!   it, which is the process that is dead.
//! - **Not `crabd`.** The guest sees connections, not the agent: a session that waits ten
//!   minutes for an approval looks like a dead one. Telling them apart needs a heartbeat in
//!   the guest protocol, on every backend, for a problem only Docker has (a libkrun microVM
//!   ends with its owner through the same kind of lifeline, on its helper's stdin).
//! - **Its own session** (`setsid`): a host that kills the agent's process group does not
//!   kill the watcher with it.
//!
//! What it does not survive: a kill of every process of the user or of the cgroup (a
//! systemd unit stopped with `KillMode=control-group`, a container runtime tearing down the
//! container the agent runs in), and a Docker daemon that does not answer for half a
//! minute. Then the sweep at the next start is what is left ([`super::host`]).
//!
//! The watcher gets no secret: it is started with a cleared environment (the variables the
//! Docker client reads, nothing else), no model key, no session.

use std::io::{Read as _, Write as _};
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use tokio::io::AsyncBufReadExt as _;

use crate::cli::{Cli, ReaperArgs};

/// The hidden subcommand.
pub const COMMAND: &str = "reap-on-exit";
/// What the watcher prints once it is in its own session and reading.
const ARMED: &str = "armed";
/// How long the agent waits for that line.
const ARM_TIMEOUT: Duration = Duration::from_secs(10);
/// Environment the watcher is started with: what the Docker client and the backend's
/// configuration read. Nothing else is passed on, in particular no model key.
const PASSED_ENV: [&str; 11] = [
    "PATH",
    "HOME",
    "TMPDIR",
    "XDG_RUNTIME_DIR",
    "DOCKER_HOST",
    "DOCKER_CONFIG",
    "DOCKER_CONTEXT",
    "DOCKER_CERT_PATH",
    "DOCKER_TLS_VERIFY",
    "DOCKER_API_VERSION",
    "SANDCRAB_DOCKER_TRANSPORT",
];
/// Tries and pause of the removal: a Docker daemon that is busy for a moment.
const REAP_TRIES: u32 = 6;
const REAP_PAUSE: Duration = Duration::from_secs(5);

/// The agent's end of the pipe. Held for the life of the process and never written: its
/// closing is the message.
#[derive(Debug)]
pub struct Lifeline {
    _pipe: tokio::process::ChildStdin,
    /// The watcher's pid, for the log.
    pub watcher: Option<u32>,
}

/// Start the watcher for this process and wait until it says it is ready. `state_root`: the
/// state root this process's sandboxes are labelled with. `crabd`: the guest binary this
/// process uses (the Docker backend checks that it has one, also to remove containers).
pub async fn arm(state_root: &Path, crabd: &Path, owner_start: u64) -> Result<Lifeline, String> {
    let exe = std::env::current_exe().map_err(|e| format!("this program's path: {e}"))?;
    let mut cmd = tokio::process::Command::new(exe);
    cmd.env_clear();
    for name in PASSED_ENV {
        if let Some(v) = std::env::var_os(name) {
            cmd.env(name, v);
        }
    }
    cmd.arg("--backend")
        .arg("docker")
        .arg("--state-dir")
        .arg(state_root)
        .arg("--crabd")
        .arg(crabd)
        .arg(COMMAND)
        .arg("--owner-pid")
        .arg(std::process::id().to_string())
        .arg("--owner-start")
        .arg(owner_start.to_string())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        // Not this process's stderr: a host that waits for the end of that pipe must not
        // wait for the watcher.
        .stderr(Stdio::null())
        .kill_on_drop(false);
    let mut child = cmd.spawn().map_err(|e| format!("starting it: {e}"))?;
    let pipe = child.stdin.take().ok_or("no pipe to it")?;
    let out = child.stdout.take().ok_or("no pipe from it")?;
    let mut line = String::new();
    let mut out = tokio::io::BufReader::new(out);
    match tokio::time::timeout(ARM_TIMEOUT, out.read_line(&mut line)).await {
        Ok(Ok(_)) if line.trim() == ARMED => Ok(Lifeline {
            _pipe: pipe,
            watcher: child.id(),
        }),
        Ok(Ok(_)) => Err("it ended before it was ready".into()),
        Ok(Err(e)) => Err(format!("reading from it: {e}")),
        Err(_) => Err(format!("not ready after {ARM_TIMEOUT:?}")),
    }
}

/// `crabagent reap-on-exit`: wait for the owner to be gone, then remove its sandboxes.
/// Runs before any async runtime exists; it builds a small one when there is work.
#[must_use]
pub fn run(cli: &Cli, args: &ReaperArgs) -> u8 {
    // A session of its own: a signal to the owner's process group (a terminal's hang-up,
    // a host's `kill -9 -<pgid>`) does not reach this process. Fails only for a process
    // that leads its group already, which a child that was just started does not.
    let _ = rustix::process::setsid();
    {
        let mut out = std::io::stdout().lock();
        if writeln!(out, "{ARMED}").and_then(|()| out.flush()).is_err() {
            // Nobody reads: the owner is gone before it had a sandbox.
            return 0;
        }
    }
    // The owner never writes: this returns when it is gone, however it went.
    let mut rest = Vec::new();
    let _ = std::io::stdin().lock().read_to_end(&mut rest);
    reap(cli, args)
}

#[cfg(feature = "docker")]
fn reap(cli: &Cli, args: &ReaperArgs) -> u8 {
    let Ok(rt) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    else {
        return 1;
    };
    let scope = sandcrab_sdk::ReapScope::OwnerGone {
        pid: args.owner_pid,
        start: args.owner_start,
    };
    rt.block_on(async {
        for attempt in 1..=REAP_TRIES {
            // Built per try: a daemon that was restarting gets a new connection.
            let reaped = match crate::session::build_sandcrab_with(cli, None, Some(Duration::ZERO))
            {
                Ok(sc) => sc.reap_orphans(scope).await.map_err(|e| e.to_string()),
                Err(e) => Err(format!("{e:#}")),
            };
            match reaped {
                Ok(_) => return 0,
                // Stderr is nobody's when the agent started this; it is a terminal when a
                // person runs it by hand to see why it removes nothing.
                Err(e) => {
                    eprintln!("crabagent reap-on-exit: try {attempt} of {REAP_TRIES}: {e}");
                    if attempt < REAP_TRIES {
                        tokio::time::sleep(REAP_PAUSE).await;
                    }
                }
            }
        }
        1
    })
}

#[cfg(not(feature = "docker"))]
fn reap(_: &Cli, _: &ReaperArgs) -> u8 {
    0
}
