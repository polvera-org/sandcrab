//! The process entry point of both binaries, `crab` and `sandcrab-agent` (its name in 0.4.x,
//! kept during 0.5.x): one program, whose `--version` and `--help` follow the name it was
//! started by ([`crate::names::program_name`]).

use std::process::ExitCode;

use crate::cli::{Cli, Command};

/// Parse the command line ([`Cli::parse_as`]) and run.
pub fn main() -> ExitCode {
    let started = std::time::Instant::now();
    let mut args = std::env::args_os();
    let name = crate::names::program_name(args.next().as_deref());
    // Started by the old name: said once, before anything else (`--version` and `--help`
    // included, on stderr). Not by the orphan watcher, which this process starts itself.
    if let Some(n) = crate::names::old_name_notice(name)
        && !args.any(|a| a == crate::acp::reaper::COMMAND)
    {
        eprintln!("{n}");
    }
    let cli = Cli::parse_as(name);
    // The orphan watcher of `crab acp`: no logging, and it sets up its own runtime.
    if let Some(Command::ReapOnExit(args)) = &cli.command {
        return ExitCode::from(crate::acp::reaper::run(&cli, args));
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
    match rt.block_on(crate::session::main(cli, started)) {
        Ok(code) => ExitCode::from(code),
        Err(e) => {
            eprintln!("error: {e:#}");
            ExitCode::FAILURE
        }
    }
}
