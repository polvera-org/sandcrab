---
section: sandcrab-agent (formerly crabagent)
issues: [23]
---
**Renamed `crabagent` to `sandcrab-agent`**: the binary, the variables (`SANDCRAB_AGENT_*`), the scripts and the
docs (`docs/sandcrab-agent.md`). During 0.4.x the old names keep working: `crabagent` is a second binary of the same
program (its `--version` says `crabagent <version>`; the release archive holds a `crabagent` link, `install.sh` links
both), every `CRABAGENT_*` variable is read from the environment and from `.env` when its `SANDCRAB_AGENT_*` name is
not set, with one notice on stderr, and the static musl archive ships as both
`sandcrab-agent-<version>-<arch>-unknown-linux-musl.tar.gz` and `crabagent-<version>-<arch>-unknown-linux-musl.tar.gz`
(`scripts/package-sandcrab-agent-musl.sh`; the old script name runs it). The `.env` guard and the host-sandbox key
scrubbing cover both spellings. On the wire, ACP `agentInfo.name`, the `User-Agent`, the MCP `clientInfo.name` and
the `codex` provider's `originator` header now say `sandcrab-agent`.
