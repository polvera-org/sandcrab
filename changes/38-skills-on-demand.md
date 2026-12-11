---
section: sandcrab-agent (formerly crabagent)
issues: [38]
---
**Skills loaded on demand**: sessions find `SKILL.md` directories (`<dir>/.agents/skills/<name>/SKILL.md` of the
session's directories over ACP, never `$HOME`; the same plus the user's `<state root>/agent/skills` in the CLI)
and give the model a short `<available_skills>` index in the first user message. The model reads a skill with
`file_read` when it needs it, so no tool is added and the fixed prefix does not grow. A resume adds a
`<skills_updated>` block only when the skills changed, and compaction keeps the newest index.
`--host-owned skills` turns all of it off.
