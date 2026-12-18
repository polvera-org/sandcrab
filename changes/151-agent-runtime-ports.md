---
section: sandcrab-agent (formerly crabagent)
issues: [151]
---
The agent now reaches session storage, skills, context management, the turn engine, memory and knowledge
through replaceable ports. The file journal stays the default, an in-memory store can resume a session
through the same assembly, an external engine can drive a turn through the same validated tool and event
path, and a host can own memory or the new `knowledge` extension independently (both stay disabled unless
a host or plugin binds them).
