---
section: sandcrab-agent (formerly crabagent)
issues: [112]
---
`sandcrab-agent serve` exposes Responses, model listing and session management over a private Unix socket
or a loopback TCP listener with bearer authentication. Idle sessions close after `--session-idle-timeout`
and resume from their journal; a continued session keeps its template, working directory and mounts.
