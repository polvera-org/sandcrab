//! `crabd` — Sandcrab guest daemon.
//!
//! ```text
//! crabd serve (--unix <path> | --tcp <addr> | --vsock <port> | --ws <addr>)
//!             [--default-cwd /workspace]
//!             [--auth-token-file <path>] [--forward-port <port>]... [--max-forward-conns N]
//!             [--sync-root <path>]...
//! crabd relay --tcp <addr> --unix <path>   # TCP -> Unix socket pump (Docker TCP transport)
//! crabd init        # PID 1 of a microVM (also selected automatically when PID == 1)
//! crabd supervise   # started by `serve` for each `process.open`; not for humans
//! crabd probe       # the self-test's in-sandbox half
//! crabd prepare --config <file>   # root, cloud sandboxes: sync roots, then `serve --ws` as the user
//! crabd seal <path>...            # root: bind-remount a synced read-only mount read-only
//! crabd net-deny    # Docker backend helper: unreachable routes for link-local and the host, then exit
//! ```
//!
//! Subcommands:
//! - `serve`: answer framed JSON-RPC tool calls (see the `sandcrab_guest` library docs).
//! - `relay`: copy bytes between TCP clients and `crabd`'s Unix socket (see
//!   `sandcrab_guest::relay`); authentication stays end to end in `serve`.
//! - `init`: PID 1 mode for microVMs that mounts the rootfs / workspaces, takes config over
//!   the vsock control port and spawns `crabd serve` (see `sandcrab_guest::init`).
//!
//! Logs go to stderr (`RUST_LOG`, default `info`).

use std::{path::PathBuf, process::ExitCode, sync::Arc, time::Duration};

use clap::{Args, Parser, Subcommand};
use sandcrab_guest::{
    AuthConfig, ListenAddr, Server, ServerConfig, ToolContext,
    relay::{Relay, RelayConfig},
    server::shutdown_signal,
};
use tracing::{error, info, warn};
use tracing_subscriber::EnvFilter;

#[derive(Debug, Parser)]
#[command(name = "crabd", version, about = "Sandcrab guest daemon")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Serve tool calls over a Unix socket, TCP, vsock or WebSocket.
    Serve(ServeArgs),
    /// Relay TCP connections to a `crabd serve --unix` socket (no auth of its own).
    Relay(RelayArgs),
    /// Run as PID 1 of a Sandcrab microVM (mounts, control port, spawns `serve`).
    Init,
}

#[derive(Debug, Args)]
struct ServeArgs {
    #[command(flatten)]
    listen: ListenArgs,

    /// Default working directory for relative tool paths and commands.
    #[arg(long, value_name = "PATH", default_value = "/workspace")]
    default_cwd: PathBuf,

    /// Max concurrently served connections. With --auth-token-file, connections that have not
    /// authenticated yet have their own small budget and do not count.
    #[arg(long, value_name = "N", default_value_t = 64, value_parser = clap::value_parser!(u32).range(1..))]
    max_connections: u32,

    /// Max concurrently running requests per connection.
    #[arg(long, value_name = "N", default_value_t = 64, value_parser = clap::value_parser!(u32).range(1..))]
    max_inflight: u32,

    /// Max concurrently open `tunnel.open` port forwards (separate from --max-connections).
    #[arg(long, value_name = "N", default_value_t = 64, value_parser = clap::value_parser!(u32).range(1..))]
    max_tunnels: u32,

    /// Max `process.open` programs running at once.
    #[arg(long, value_name = "N", default_value_t = sandcrab_protocol::process::DEFAULT_MAX_PROCESSES, value_parser = clap::value_parser!(u32).range(1..))]
    max_processes: u32,

    /// Forward this guest loopback port to the host (`forward.listen`). Repeatable; at most
    /// 16 ports, no duplicates. Bound on 127.0.0.1 (and [::1]) before serving.
    #[arg(long = "forward-port", value_name = "PORT", value_parser = clap::value_parser!(u16).range(1..))]
    forward_ports: Vec<u16>,

    /// Max forwarded connections open at once, all forward ports.
    #[arg(long, value_name = "N", default_value_t = sandcrab_protocol::forward::DEFAULT_MAX_FORWARD_CONNS, value_parser = clap::value_parser!(u32).range(1..))]
    max_forward_conns: u32,

    /// Grace period for in-flight requests on SIGTERM / SIGINT, in milliseconds.
    #[arg(long, value_name = "MS", default_value_t = 10_000)]
    shutdown_grace_ms: u64,

    /// Require every connection to open with an `auth` frame carrying the token in this
    /// file (64 hex digits). The file is deleted after it is read, when possible.
    #[arg(long, value_name = "PATH")]
    auth_token_file: Option<PathBuf>,

    /// Serve `workspace.import` / `workspace.export` for this directory and everything
    /// beneath it. Repeatable; absolute. Without it no path can be synced.
    #[arg(long = "sync-root", value_name = "PATH")]
    sync_roots: Vec<PathBuf>,

    /// Run as a daemon started by `crabd prepare`: leave the caller's session (`setsid`),
    /// and once the listener is bound write `ready` on stdout, then point stdout at
    /// /dev/null.
    #[arg(long, hide = true)]
    detach: bool,
}

#[derive(Debug, Args)]
struct RelayArgs {
    /// TCP address to listen on, e.g. 0.0.0.0:7070.
    #[arg(long, value_name = "ADDR")]
    tcp: String,

    /// `crabd serve` Unix socket to forward to.
    #[arg(long, value_name = "PATH")]
    unix: PathBuf,

    /// Max concurrently relayed (authenticated) connections. Connections still waiting for
    /// `crabd`'s auth verdict have their own small budget and do not count.
    #[arg(long, value_name = "N", default_value_t = 256, value_parser = clap::value_parser!(u32).range(1..))]
    max_connections: u32,
}

/// Exactly one transport.
#[derive(Debug, Args)]
#[group(required = true, multiple = false)]
struct ListenArgs {
    /// Listen on a Unix domain socket (Docker, local testing). A stale socket is replaced.
    #[arg(long, value_name = "PATH")]
    unix: Option<PathBuf>,

    /// Listen on a TCP address, e.g. 127.0.0.1:5000. Unauthenticated: loopback / private nets only.
    #[arg(long, value_name = "ADDR")]
    tcp: Option<String>,

    /// Listen on a virtio-vsock port, any CID (Firecracker; Linux only).
    #[arg(long, value_name = "PORT")]
    vsock: Option<u32>,

    /// Listen for WebSocket connections on a TCP address, path /crabd, e.g. 0.0.0.0:7070
    /// (cloud sandboxes). No TLS: a proxy in front ends it. Needs --auth-token-file.
    #[arg(long, value_name = "ADDR")]
    ws: Option<String>,
}

impl ListenArgs {
    fn addr(self) -> ListenAddr {
        match (self.unix, self.tcp, self.vsock, self.ws) {
            (Some(p), _, _, _) => ListenAddr::Unix(p),
            (_, Some(a), _, _) => ListenAddr::Tcp(a),
            (_, _, Some(port), _) => ListenAddr::Vsock(port),
            (_, _, _, Some(a)) => ListenAddr::Ws(a),
            (None, None, None, None) => unreachable!("clap requires exactly one transport"),
        }
    }
}

fn main() -> ExitCode {
    // Before clap: the kernel starts `init=/sbin/crabd` without a subcommand.
    let args: Vec<_> = std::env::args_os().collect();
    if sandcrab_guest::init::is_init_invocation(std::process::id(), &args) {
        return runtime().block_on(sandcrab_guest::init::run());
    }
    // Before clap and before any runtime: they parse their own arguments and set up their own
    // runtime (`supervise` needs a single-thread one). `supervise` inherits `no_new_privs`
    // from `serve`.
    match args.get(1).and_then(|a| a.to_str()) {
        Some("supervise") => return sandcrab_guest::supervise::main(),
        Some("probe") => return sandcrab_guest::probe::main(&args[2..]),
        // Both run as root and keep their privileges: `prepare` starts `serve`, which sets
        // `no_new_privs` on itself.
        Some("prepare") => return sandcrab_guest::prepare::main(&args[2..]),
        Some("seal") => return sandcrab_guest::prepare::seal_main(&args[2..]),
        Some("net-deny") => return net_deny(),
        _ => {}
    }
    // Before the runtime starts any thread: `no_new_privs` is per thread, inherited by every
    // thread and process created afterwards (all tool processes). Fail closed.
    if let Err(e) = sandcrab_guest::hardening::forbid_privilege_gain() {
        eprintln!("crabd: cannot set no_new_privs: {e}");
        return ExitCode::FAILURE;
    }
    runtime().block_on(cli_main())
}

/// `crabd net-deny`: make the ranges no sandbox may reach unreachable in this network
/// namespace, then exit. The Docker backend runs it once, as root with `CAP_NET_ADMIN`, in a
/// helper container that shares an `unrestricted` sandbox's network namespace.
fn net_deny() -> ExitCode {
    #[cfg(target_os = "linux")]
    let result = sandcrab_guest::init::netlink::deny_routes();
    #[cfg(not(target_os = "linux"))]
    let result: std::io::Result<()> = Err(std::io::Error::other("Linux only"));
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("crabd net-deny: {e}");
            ExitCode::FAILURE
        }
    }
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("failed to build the tokio runtime")
}

async fn cli_main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_ansi(std::io::IsTerminal::is_terminal(&std::io::stderr()))
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let cli = Cli::parse();
    let result = match cli.command {
        Command::Serve(args) => serve(args).await,
        Command::Relay(args) => relay(args).await,
        Command::Init => unreachable!("handled before argument parsing"),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            error!("crabd: {e}");
            ExitCode::FAILURE
        }
    }
}

async fn serve(args: ServeArgs) -> std::io::Result<()> {
    if args.detach {
        rustix::process::setsid()?;
    }
    let detach = args.detach;
    let ctx = Arc::new(ToolContext::new(args.default_cwd));
    if !ctx.default_cwd.is_dir() {
        warn!(default_cwd = %ctx.default_cwd.display(), "default cwd is not an existing directory");
    }
    let listen = args.listen.addr();
    // Before the token file is read (and deleted): a public port without a token never starts.
    if matches!(listen, ListenAddr::Ws(_)) && args.auth_token_file.is_none() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "--ws needs --auth-token-file: the WebSocket port is reachable from the internet",
        ));
    }
    let mut config = ServerConfig::new(listen);
    config.max_connections = args.max_connections as usize;
    config.max_inflight_per_connection = args.max_inflight as usize;
    config.tunnels.max_tunnels = args.max_tunnels as usize;
    config.supervisor.max_processes = args.max_processes as usize;
    config.forwards.ports = args.forward_ports;
    config.forwards.max_conns = args.max_forward_conns as usize;
    config.sync.roots = args.sync_roots;
    config.shutdown_grace = Duration::from_millis(args.shutdown_grace_ms);
    if let Some(path) = &args.auth_token_file {
        config.auth = Some(AuthConfig::new(sandcrab_guest::auth::load_token_file(
            path,
        )?));
    }

    let shutdown = shutdown_signal()?;
    let server = Server::bind(config, ctx).await?;
    info!(
        version = sandcrab_guest::CRABD_VERSION,
        protocol = sandcrab_protocol::PROTOCOL_VERSION,
        endpoint = %server.endpoint(),
        "crabd listening"
    );
    if detach {
        // `crabd prepare` waits for this line, and for nothing after it.
        use std::io::Write;
        let mut out = std::io::stdout();
        out.write_all(sandcrab_guest::prepare::READY_LINE.as_bytes())?;
        out.flush()?;
        let null = std::fs::OpenOptions::new().write(true).open("/dev/null")?;
        rustix::stdio::dup2_stdout(&null)?;
    }
    server.run(shutdown).await
}

async fn relay(args: RelayArgs) -> std::io::Result<()> {
    let shutdown = shutdown_signal()?;
    let relay = Relay::bind(RelayConfig {
        max_connections: args.max_connections as usize,
        ..RelayConfig::new(args.tcp, args.unix)
    })
    .await?;
    info!(
        version = sandcrab_guest::CRABD_VERSION,
        listen = %relay.local_addr()?,
        "crabd relay listening"
    );
    relay.run(shutdown).await
}
