---
section: sandcrab-agent (formerly crabagent)
issues: [91]
---
A provider with no default model (OpenRouter, a custom base URL) no longer stops the start right after `/login`:
on a terminal the agent lists the provider's models, asks for a filter, saves the pick as that provider's model and
goes on. Without a terminal the error is unchanged (`--model` or `SANDCRAB_AGENT_MODEL`).
