---
section: sandcrab-agent (formerly crabagent)
issues: [25]
---
**Context budget enforced in CI**: a `cargo test` (`sandcrab-bench`, `src/agent/budget.rs`) builds the fixed prefix
of an `acp --host-sandbox` session with the agent's own code (0, 20 and 100 MCP tools), and of a sandboxed session on
the `base` template, counts it in `o200k_base` tokens and fails when it grows past its ceiling. The accepted target
is 2,500 tokens; until it is met the ceiling is today's count, a ratchet that must be lowered when the prefix shrinks.
`sandcrab-agent --context-report` prints the host-sandbox prefix part by part, and refuses a task or subcommand.
