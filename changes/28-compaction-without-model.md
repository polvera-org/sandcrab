---
section: sandcrab-agent (formerly crabagent)
issues: [28]
---
The agent first stubs old tool results at a compaction trigger, keeping the originals in the session journal. If
needed, it asks for a summary using the original cached history and drops old rounds only as a last resort.
The default automatic trigger is 40% of the usable context window, configurable with `--compact-at`.
