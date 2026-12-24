---
section: crab (formerly sandcrab-agent)
---
A host that embeds the agent sets how many model requests one prompt may make, with `AgentBuilder::max_turns`.
Before, only the command line could (`--max-turns`), and an embedded agent always stopped after 100.
