---
section: sandcrab-agent (formerly crabagent)
issues: [86]
---
A tool call that runs longer than 3 s prints a `still running` line (then every 30 s), a session whose sandbox could
not start no longer ends with `interrupted`, and `never falls back to another backend` is said once.
