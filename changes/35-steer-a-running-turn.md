---
section: crab (formerly sandcrab-agent)
---
A host that embeds the agent can send a user message into a running turn, with `EngineHandle::steer`. The model gets
it after the results of the running tool calls, or in one more step if it had just given its last answer. The call
answers `Taken` or `NotTaken`, so the host knows whether it still has the message to send.
