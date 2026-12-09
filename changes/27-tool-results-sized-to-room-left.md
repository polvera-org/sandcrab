---
section: sandcrab-agent (formerly crabagent)
issues: [27]
---
A tool result is sized to the room the conversation has left: one round may take a twelfth of what is left in the
window minus the answer reserve (at 2 bytes a token), shared by its calls, between 2 KiB and `--max-result-bytes`
(was: up to 96 KiB each, a quarter of the window per round). A cut result says how to ask that tool for less
(`offset`/`limit`, `pattern`/`root`/`glob`, `path`/`depth`, filtering a command). Automatic compaction runs at 70%
(`--compact-at`, was 80%) of the window minus the reserve, 126k tokens on a 200k window, so a long session is
compacted while its results are still well above the floor. In `sandcrab-bench agent`, `large-output` sends 132,461
tokens instead of 244,451 and the 50-prompt `long-session` 7,643,288 instead of 7,987,559; `typical` is unchanged.
