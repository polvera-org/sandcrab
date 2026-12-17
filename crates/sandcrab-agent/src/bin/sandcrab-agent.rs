//! `sandcrab-agent`: the agent's name in 0.4.x, kept as a second binary during 0.5.x. The
//! same program as `crab` (`--version` says `sandcrab-agent <version>`, and one line on stderr
//! says the new name).

fn main() -> std::process::ExitCode {
    sandcrab_agent::entry::main()
}
