//! `sandcrab-agent acp`: the agent as an [Agent Client Protocol](https://agentclientprotocol.com)
//! (version 1) agent. A host program starts the process and speaks newline-delimited
//! JSON-RPC 2.0 on its stdin / stdout; stdout carries protocol messages only, logs go to
//! stderr.
//!
//! - [`rpc`]: JSON-RPC frames and errors.
//! - [`map`]: engine events → `session/update`s, turn outcomes → stop reasons, tool calls →
//!   kind, title, locations, diffs. Pure.
//! - [`conn`]: the ordered outgoing queue and this side's pending requests.
//! - [`permission`]: modes, and asking the client before a call that changes something.
//! - [`llm`]: a model client whose model can change between turns.
//! - [`prefix`]: a session's system prompt and tool definitions, and the
//!   `--context-report` that prints them.
//! - [`server`]: the method handlers, one engine per session, over any reader / writer and
//!   any [`server::Host`].
//! - [`host`]: the real host (Anthropic API, a sandbox per session).
//! - `local`: the tools of `--host-sandbox` mode, run in this process (feature
//!   `host-sandbox`).
//! - [`reaper`]: the process that removes a killed agent's Docker sandboxes.
//!
//! The wire types are owned here, as `serde_json` values built and read where they are
//! used, not taken from the protocol's published Rust schema crate: this agent needs a
//! dozen small shapes, reads clients leniently (unknown fields are ignored, as the protocol
//! asks), and the crate moves fast and gates much of what a client sends in practice behind
//! unstable features.

pub mod conn;
pub mod host;
pub mod llm;
#[cfg(feature = "host-sandbox")]
pub mod local;
pub mod map;
pub mod permission;
pub mod prefix;
pub mod reaper;
pub mod rpc;
pub mod server;

use std::sync::Arc;
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::{Duration, Instant};

use self::host::SandboxHost;
use self::map::Mode;
use self::server::{Host, ServeEnd, ServerOptions};
use crate::cli::{AcpArgs, Cli};
use crate::session::{EXIT_CLEANUP_BOUND, TERMINATE_BOUND};

/// Resolves with the number of the first SIGTERM, SIGINT, SIGHUP or SIGQUIT.
async fn terminated(got: Arc<AtomicI32>) {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let (tx, mut rx) = tokio::sync::mpsc::channel::<i32>(1);
        for sig in [15, 2, 1, 3] {
            match signal(SignalKind::from_raw(sig)) {
                Ok(mut stream) => {
                    let tx = tx.clone();
                    tokio::spawn(async move {
                        if stream.recv().await.is_some() {
                            let _ = tx.send(sig).await;
                        }
                    });
                }
                Err(e) => tracing::warn!(signal = sig, error = %e, "cannot install signal handler"),
            }
        }
        drop(tx);
        match rx.recv().await {
            Some(sig) => got.store(sig, Ordering::Relaxed),
            None => std::future::pending().await,
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
        got.store(2, Ordering::Relaxed);
    }
}

/// The `sandcrab-agent acp` command: serve one client on stdin / stdout until it closes its side
/// or a signal arrives; every sandbox is destroyed before the process ends.
///
/// **Every way out is bounded.** From the moment stdin ends or a termination signal
/// arrives, the process is gone within [`TERMINATE_BOUND`], whatever state it is in: a
/// backend that does not answer, a client that holds stdout open without reading, a signal
/// that arrives after stdin ended. The signal handlers and both watchdogs are tasks of
/// their own, started here and not by the read loop, so that they act when the read loop
/// is over or stuck.
///
/// A process that is killed outright (SIGKILL) destroys nothing. On Docker its sandboxes
/// are removed by the orphan watcher it started ([`reaper`]); what even that leaves is
/// removed by the next `sandcrab-agent acp` on the same state root, as it starts
/// ([`SandboxHost::sweep`]).
pub async fn main(cli: Cli, args: AcpArgs, started: Instant) -> anyhow::Result<u8> {
    let ending = Arc::new(tokio::sync::Notify::new());
    let opts = ServerOptions {
        startup: cli.startup_owned(Some(&args))?,
        sessions_dir_explicit: args.sessions_dir.is_some(),
        compact_at_explicit: cli.compact_at_explicit,
        default_mode: Mode::parse(&args.mode).unwrap_or(Mode::Ask),
        permission_timeout: Duration::from_secs(args.permission_timeout_secs.max(1)),
        mcp_connect_timeout: Duration::from_secs(args.mcp_connect_timeout_secs.max(1)),
        mcp_call_timeout: Duration::from_secs(args.mcp_call_timeout_secs.max(1)),
        max_turns: cli.max_turns,
        limits: cli.limits(),
        process_start: Some(started),
        ending: Some(ending.clone()),
    };
    let host = Arc::new(SandboxHost::new(cli, &args)?);
    // In the background: `initialize` does not wait for Docker. A session does.
    let starter = host.clone();
    tokio::spawn(async move {
        starter.sweep().await;
        starter.watch().await;
    });
    let signal = Arc::new(AtomicI32::new(0));
    // The exit code of a process that could not finish its cleanup in time: the signal's
    // when there was one, else a failure (stdin ended, and something is still up).
    let overdue = |signal: &AtomicI32| match signal.load(Ordering::Relaxed) {
        0 => 1,
        sig => 128 + sig,
    };
    // A signal: the sandboxes are destroyed at once, next to the orderly end of the
    // sessions and not after it. Whoever sent the signal may kill this process a moment
    // later, and a destroy that has reached the backend by then still completes.
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    {
        let (host, signal) = (host.clone(), signal.clone());
        tokio::spawn(async move {
            terminated(signal.clone()).await;
            // The same bound as the command line: whatever a backend does, the process is
            // gone `TERMINATE_BOUND` after the signal.
            tokio::spawn(async move {
                tokio::time::sleep(TERMINATE_BOUND).await;
                eprintln!(
                    "warning: sandbox cleanup not finished after {TERMINATE_BOUND:?}; exiting"
                );
                std::process::exit(overdue(&signal));
            });
            let _ = stop.send(());
            host.shutdown().await;
        });
    }
    // The end of stdin starts the same clock.
    {
        let (ending, signal) = (ending.clone(), signal.clone());
        tokio::spawn(async move {
            ending.notified().await;
            tokio::time::sleep(TERMINATE_BOUND).await;
            eprintln!("warning: sandbox cleanup not finished after {TERMINATE_BOUND:?}; exiting");
            std::process::exit(overdue(&signal));
        });
    }
    let end = server::serve(
        tokio::io::BufReader::new(tokio::io::stdin()),
        tokio::io::stdout(),
        host.clone() as Arc<dyn Host>,
        opts,
        async {
            // Never resolves without a signal: the sender lives as long as its task.
            if stopped.await.is_err() {
                std::future::pending::<()>().await;
            }
        },
    )
    .await;
    // Each session's engine has destroyed its own sandbox, in bounded time; this waits for
    // a teardown still under way (also the one a signal started: it holds what it took).
    if tokio::time::timeout(EXIT_CLEANUP_BOUND, host.shutdown())
        .await
        .is_err()
    {
        eprintln!("warning: sandbox cleanup not finished after {EXIT_CLEANUP_BOUND:?}; exiting");
    }
    // Not a return, on either way out: a read of stdin that is still blocked, or a write to
    // a stdout nobody reads, would keep the runtime from shutting down.
    let code = match (end, signal.load(Ordering::Relaxed)) {
        (ServeEnd::Eof, 0) => 0,
        // A signal, also one that arrived after stdin had ended.
        (_, sig) => 128 + sig,
    };
    std::process::exit(code)
}
