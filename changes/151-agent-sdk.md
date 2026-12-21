---
section: crab (formerly sandcrab-agent)
issues: [151]
---
The agent is an embeddable SDK now: `AgentBuilder` opens a session over six replaceable ports
(`context`, `store`, `skills`, `engine`, `memory`, `knowledge`), picks execution with `sandbox(spawner)`,
`executor_factory(...)` or `without_tools()`, and takes the model and executor of your choice. The file
journal stays the default and an in-memory store can resume through the same assembly, an external engine
drives a turn through the same validated tool and event path, and a host can own memory or the `knowledge`
extension independently (both stay disabled unless a host or plugin binds them). A host can also take
ownership of features it already has (sessions, skills, compaction, approvals, MCP): an ownership flag is a
suppression decision, never an automatic callback. The optional memory and knowledge tools give scoped reads
on demand. The docs now present Sandcrab as an open-source Rust SDK for building agents and running their
tools: new embedding, ownership, session and execution guides, a rewritten README, docs hub, walkthrough,
presentation and landing, and corrected benchmark evidence with accessibility fixes.
