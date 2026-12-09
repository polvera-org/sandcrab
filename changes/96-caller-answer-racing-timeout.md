---
section: sandcrab-agent (formerly crabagent)
issues: [96]
---
A caller's answer that lands as its tool call times out or is cancelled is no longer lost: when
`submit_tool_result` takes it, it is the call's result, and otherwise the caller gets an `Error` event.
