---
section: sandcrab-agent (formerly crabagent)
issues: [24]
---
A command-line session's sandbox has no TTL: it lives until the session ends, instead of being removed under an
idle session after the 30-minute default (`crabagent acp` already set none).
