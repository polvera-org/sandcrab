//! The orphan watcher: what destroys the Docker sandboxes of a `sandcrab-agent acp` that was
//! killed.
//!
//! A process that gets SIGKILL (from its host, from the kernel's OOM killer) destroys
//! nothing, and a Docker container does not end with the process that started it: it would
//! stay, with the session's directories mounted read-write and with whatever the model had
//! started in it, until another `sandcrab-agent acp` happened to start on the same state root.
//!
//! So `sandcrab-agent acp` on the Docker backend starts one small process of its own, once,
//! before its first sandbox: the same binary, as `sandcrab-agent reap-on-exit`. The two share a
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
//! - **Deaf to SIGTERM, SIGHUP, SIGINT and SIGQUIT**, from before it says it is ready to
//!   its end: a host that stops an agent often kills it and then sends a termination signal
//!   to every process the user has left. That is the moment the watcher has its one job to
//!   do, and there is nothing a signal could ask of it: it ends by itself.
//! - **A hard end**: [`REAP_DEADLINE`] after the owner is gone the process exits, whatever
//!   it is waiting for. A process that ignores signals must not be one that can stay.
//!
//! It keeps nothing of the owner's: a session and a process group of its own, `/` as its
//! working directory, its own pipes (the owner's stdin, stdout and stderr are not passed
//! on), no descriptor the owner opened.
//!
//! What it does not survive: SIGKILL, so a host that kills every process of the user or of
//! the cgroup with it (a systemd unit stopped with `KillMode=control-group`, a container
//! runtime tearing down the container the agent runs in), and a Docker daemon that does
//! not answer within [`REAP_DEADLINE`]. Then the sweep at the next start is what is left
//! ([`super::host`]).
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
/// Pause between tries of the removal: a Docker daemon that is busy for a moment.
#[cfg(feature = "docker")]
const REAP_PAUSE: Duration = Duration::from_secs(5);
/// The watcher's whole life after its owner is gone. Not a budget the tries add up to: a
/// thread ends the process when it is over, also when a call to Docker never returns.
pub const REAP_DEADLINE: Duration = Duration::from_secs(30);
/// SIGTERM, SIGHUP, SIGINT, SIGQUIT: what a host sends to end processes. SIGKILL cannot
/// be ignored, and is what the sweep at the next start is for.
const IGNORED_SIGNALS: [i32; 4] = [15, 1, 2, 3];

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
    // Absolute: the watcher does not stay in this process's working directory.
    let state_root = std::path::absolute(state_root).unwrap_or_else(|_| state_root.to_owned());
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
        .arg(&state_root)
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

/// `sandcrab-agent reap-on-exit`: wait for the owner to be gone, then remove its sandboxes.
/// Runs before any async runtime exists; it builds a small one, which idles until there is
/// work.
#[must_use]
pub fn run(cli: &Cli, args: &ReaperArgs) -> u8 {
    // A session of its own: a signal to the owner's process group (a terminal's hang-up,
    // a host's `kill -9 -<pgid>`) does not reach this process. Fails only for a process
    // that leads its group already, which a child that was just started does not.
    let _ = rustix::process::setsid();
    // Not the owner's working directory: this process must not be what keeps it busy.
    let _ = std::env::set_current_dir("/");
    let Ok(rt) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    else {
        return 1;
    };
    // Before it says it is ready: the owner starts no sandbox until then, so there is no
    // moment in which a sandbox exists and a termination signal still ends this process.
    // Not ready at all when it cannot: the owner then warns, as for a watcher that could
    // not be started.
    let Ok(_deaf) = ignore_termination_signals(&rt) else {
        return 1;
    };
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
    // The hard end. A thread and not a timeout around the work: it also holds when the
    // work does not yield. If the thread cannot be started the work is still bounded by
    // its own deadline below, wherever it yields.
    let _ = std::thread::Builder::new()
        .name("deadline".into())
        .spawn(|| {
            std::thread::sleep(REAP_DEADLINE);
            eprintln!("sandcrab-agent reap-on-exit: gave up after {REAP_DEADLINE:?}");
            std::process::exit(1);
        });
    reap(&rt, cli, args)
}

/// Take SIGTERM, SIGHUP, SIGINT and SIGQUIT away from their default action, for the life
/// of the process: each gets a handler that only notes the signal, and nothing ever reads
/// the note. (Not `SIG_IGN`, which needs `unsafe` here; the effect differs in one way,
/// which is welcome: a program this process would start gets the default actions back.)
/// The handlers restart an interrupted system call, so the read of the pipe goes on.
fn ignore_termination_signals(
    rt: &tokio::runtime::Runtime,
) -> std::io::Result<Vec<tokio::signal::unix::Signal>> {
    use tokio::signal::unix::{SignalKind, signal};
    let _in_runtime = rt.enter();
    IGNORED_SIGNALS
        .into_iter()
        .map(|sig| signal(SignalKind::from_raw(sig)))
        .collect()
}

#[cfg(feature = "docker")]
fn reap(rt: &tokio::runtime::Runtime, cli: &Cli, args: &ReaperArgs) -> u8 {
    let scope = sandcrab_sdk::ReapScope::OwnerGone {
        pid: args.owner_pid,
        start: args.owner_start,
    };
    let work = async {
        let mut attempt = 0u32;
        loop {
            attempt += 1;
            // Built per try: a daemon that was restarting gets a new connection.
            let reaped = match crate::session::build_sandcrab_with(cli, None, Some(Duration::ZERO))
            {
                Ok(sc) => sc.reap_orphans(scope).await.map_err(|e| e.to_string()),
                Err(e) => Err(format!("{e:#}")),
            };
            match reaped {
                Ok(_) => return 0u8,
                // Stderr is nobody's when the agent started this; it is a terminal when a
                // person runs it by hand to see why it removes nothing.
                Err(e) => {
                    eprintln!("sandcrab-agent reap-on-exit: try {attempt}: {e}");
                    tokio::time::sleep(REAP_PAUSE).await;
                }
            }
        }
    };
    rt.block_on(async { tokio::time::timeout(REAP_DEADLINE, work).await.unwrap_or(1) })
}

#[cfg(not(feature = "docker"))]
fn reap(_: &tokio::runtime::Runtime, _: &Cli, _: &ReaperArgs) -> u8 {
    0
}
