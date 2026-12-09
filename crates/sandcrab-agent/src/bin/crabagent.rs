//! `crabagent`: the agent's name before 0.4.0, kept as a second binary during 0.4.x. The same
//! program as `sandcrab-agent` (`--version` says `crabagent <version>`).

fn main() -> std::process::ExitCode {
    sandcrab_agent::entry::main()
}
