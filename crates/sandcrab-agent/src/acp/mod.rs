//! `crabagent acp`: the agent as an [Agent Client Protocol](https://agentclientprotocol.com)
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
//! - [`server`]: the method handlers, one engine per session, over any reader / writer and
//!   any [`server::Host`].
//! - [`host`]: the real host (Anthropic API, a sandbox per session).
//!
//! The wire types are owned here, as `serde_json` values built and read where they are
//! used, not taken from the protocol's published Rust schema crate: this agent needs a
//! dozen small shapes, reads clients leniently (unknown fields are ignored, as the protocol
//! asks), and the crate moves fast and gates much of what a client sends in practice behind
//! unstable features.

pub mod conn;
pub mod host;
pub mod llm;
pub mod map;
pub mod permission;
pub mod rpc;
pub mod server;

use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{Arc, Mutex};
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

/// The `crabagent acp` command: serve one client on stdin / stdout until it closes its side
/// or a signal arrives; every sandbox is destroyed before the process ends.
///
/// A process that is killed outright (SIGKILL) destroys nothing. What it leaves is removed
/// by the next `crabagent acp` on the same state root, as it starts ([`SandboxHost::sweep`]).
pub async fn main(cli: Cli, args: AcpArgs, started: Instant) -> anyhow::Result<u8> {
    let opts = ServerOptions {
        default_mode: Mode::parse(&args.mode).unwrap_or(Mode::Ask),
        permission_timeout: Duration::from_secs(args.permission_timeout_secs.max(1)),
        mcp_connect_timeout: Duration::from_secs(args.mcp_connect_timeout_secs.max(1)),
        mcp_call_timeout: Duration::from_secs(args.mcp_call_timeout_secs.max(1)),
        max_turns: cli.max_turns,
        limits: cli.limits(),
        process_start: Some(started),
    };
    let host = Arc::new(SandboxHost::new(cli, &args)?);
    // In the background: `initialize` does not wait for Docker. A session does.
    let sweeper = host.clone();
    tokio::spawn(async move { sweeper.sweep().await });
    let signal = Arc::new(AtomicI32::new(0));
    // A signal: the sandboxes are destroyed at once, next to the orderly end of the
    // sessions and not after it. Whoever sent the signal may kill this process a moment
    // later, and a destroy that has reached the backend by then still completes.
    let destroying: Arc<Mutex<Option<tokio::task::JoinHandle<()>>>> = Arc::default();
    let on_signal = {
        let (host, signal, destroying) = (host.clone(), signal.clone(), destroying.clone());
        async move {
            terminated(signal.clone()).await;
            // The same bound as the command line: whatever a backend does, the process is
            // gone `TERMINATE_BOUND` after the signal.
            tokio::spawn(async move {
                tokio::time::sleep(TERMINATE_BOUND).await;
                eprintln!(
                    "warning: sandbox cleanup not finished after {TERMINATE_BOUND:?}; exiting"
                );
                std::process::exit(128 + signal.load(Ordering::Relaxed));
            });
            let all = tokio::spawn(async move { host.shutdown().await });
            *destroying.lock().expect("lock") = Some(all);
        }
    };
    let end = server::serve(
        tokio::io::BufReader::new(tokio::io::stdin()),
        tokio::io::stdout(),
        host.clone() as Arc<dyn Host>,
        opts,
        on_signal,
    )
    .await;
    let destroying = destroying.lock().expect("lock").take();
    if let Some(all) = destroying {
        let _ = all.await;
    }
    // Each session's engine has destroyed its own sandbox, in bounded time; this waits for
    // a teardown still under way.
    if tokio::time::timeout(EXIT_CLEANUP_BOUND, host.shutdown())
        .await
        .is_err()
    {
        eprintln!("warning: sandbox cleanup not finished after {EXIT_CLEANUP_BOUND:?}; exiting");
    }
    match end {
        ServeEnd::Eof => Ok(0),
        // Not a return: a read of stdin that is still blocked would keep the runtime from
        // shutting down.
        ServeEnd::Shutdown => std::process::exit(128 + signal.load(Ordering::Relaxed)),
    }
}
