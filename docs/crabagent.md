# crabagent

This is the old guide URL for the Sandcrab coding agent. The program is `crab` now: it was
`sandcrab-agent` in 0.4.x and `crabagent` before 0.4.0. The `crabagent` binary and the
`CRABAGENT_*` variables are gone (the variables are `SANDCRAB_AGENT_*`), and the Cargo package
is still `sandcrab-agent`.

The guide is [crab.md](crab.md). Start at one of its canonical sections:

- [Zero-config start](crab.md#zero-config-start): install, credentials, the selected backend,
  a first task and resume.
- [Names](crab.md#names): what changed and what did not.
- [ACP mode](crab.md#acp-mode): `crab acp` for an editor or orchestrator.
- [Serve mode](crab.md#serve-mode): `crab serve`, the Responses API.

## Model providers

The provider guide moved to [crab.md: Model providers](crab.md#model-providers): Anthropic,
OpenAI-compatible servers (Chat Completions or Responses), OpenCode Go, OpenRouter, SubQ, the
OpenAI API and ChatGPT.
