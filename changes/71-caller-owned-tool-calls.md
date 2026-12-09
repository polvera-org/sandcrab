---
section: sandcrab-agent (formerly crabagent)
issues: [71]
---
The engine can leave tool calls to its caller: calls of the tools named in `EngineConfig::caller_tools` are announced
with a `ToolCallWaiting` event instead of running in the sandbox, and the caller answers them with
`EngineHandle::submit_tool_result`. Several can wait at once beside sandbox calls, a round of only caller calls never
starts the sandbox, an unanswered call becomes a `caller_tool_timeout` error the model sees after
`caller_tool_timeout` (default 300 s), and a cancel or close ends the wait at once.
