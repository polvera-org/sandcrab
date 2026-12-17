---
section: Breaking changes (upgrade notes)
issues: [140]
---
The coding agent is now `crab`. `sandcrab-agent` still works as an alias binary during 0.5.x (`--version` and
`--help` say the name it was started by, and one line on stderr names `crab`); the `crabagent` binary is gone.
Variables keep their `SANDCRAB_AGENT_*` names; `CRABAGENT_*` variables are no longer read, and one line on stderr
names each one set, with the `SANDCRAB_AGENT_*` name to use. ACP `agentInfo.name`, the user agent and the stderr
prefix say `crab`; the `serve` model alias is `crab` (`sandcrab-agent` still accepted). Saved keys, settings and
sessions under `<state root>/agent/` keep working. Release archives: the static musl build ships as `crab-*` (with a
`sandcrab-agent` link) and `sandcrab-agent-*`, the full archive holds `crab` with a `sandcrab-agent` link, and
`scripts/package-sandcrab-agent-musl.sh` is now `scripts/package-crab-musl.sh` (the old name forwards to it). No
`crabagent-*` archives are built any more: a downstream host that pins `crabagent-*` (Polvo) must move to `crab-*`.
