---
section: sandcrab-agent (formerly crabagent)
issues: [27]
---
A tool result is sized to the room the conversation has left: one round may take a tenth of what is left before
compaction (at 2 bytes a token), shared by its calls, between 2 KiB and `--max-result-bytes` (was: up to 96 KiB
each, a quarter of the window per round). A cut result says how to ask that tool for less (`offset`/`limit`,
`pattern`/`root`/`glob`, `path`/`depth`, filtering a command). The `large-output` bench sends 127,162 tokens instead
of 244,991.
