//! `crabagent` binary. See the crate README.

use std::process::ExitCode;

use clap::Parser;
use sandcrab_agent::cli::{Cli, Command};

fn main() -> ExitCode {
    let started = std::time::Instant::now();
    let cli = Cli::parse();
    // The orphan watcher of `crabagent acp`: no logging, and it sets up its own runtime.
    if let Some(Command::ReapOnExit(args)) = &cli.command {
        return ExitCode::from(sandcrab_agent::acp::reaper::run(&cli, args));
    }
    let filter = match cli.verbose {
        // The "disk_mb not enforced" warning is part of the session's backend warning line.
        0 => "warn,sandcrab_backend_docker::disk_limit=off",
        1 => "info,sandcrab=debug,sandcrab_agent=debug",
        _ => "debug",
    };
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(filter)),
        )
        .init();

    let rt = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("error: cannot start tokio runtime: {e}");
            return ExitCode::FAILURE;
        }
    };
    match rt.block_on(sandcrab_agent::session::main(cli, started)) {
        Ok(code) => ExitCode::from(code),
        Err(e) => {
            eprintln!("error: {e:#}");
            ExitCode::FAILURE
        }
    }
}
