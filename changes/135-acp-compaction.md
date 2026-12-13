---
section: sandcrab-agent (formerly crabagent)
issues: [135]
---
Over ACP, a client that advertises `clientCapabilities.session.compaction` gets compactions as standard
`compaction_update` notifications (`in_progress`, then `completed`, `failed` or `cancelled`) with the reason,
method and token counts in `_meta.sandcrab`. `/compact` sent as a prompt compacts the conversation without a
model turn, and the agent lists it in `available_commands_update`. Clients that do not advertise the
capability get the `usage_update` of 0.4.1 unchanged.
