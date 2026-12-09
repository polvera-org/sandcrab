---
section: sandcrab-agent (formerly crabagent)
issues: [72]
---
The engine can start its sandbox only when a tool call needs one and stop it while the session is idle:
`SandboxExecutor::lazy` starts none until the first call that runs in the sandbox (text, caller-tool and MCP rounds
start nothing; calls that wait together share one spawn), and with `EngineConfig::sandbox_idle_timeout` the sandbox
is stopped between turns once that time has passed, reported with a `SandboxStopped` event (one still starting is
kept and tried again a timeout later; `ToolExecutor::stop_idle` returns an `IdleStop`). The next prompt then tells
the model the sandbox is new, and its next sandbox call starts a fresh one. The command line and `sandcrab-agent acp`
still start the sandbox with the session.
