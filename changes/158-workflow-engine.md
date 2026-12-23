---
section: Other
issues: [158]
---
New crate `sandcrab-workflow`: a workflow engine that needs no sandbox and no agent. A workflow is a YAML file of
steps with dependencies; the engine runs each step when its dependencies are done, retries, cancels a run or one
step and waits until the work has really stopped, and after a restart of the host runs the unfinished steps again.
Step types are the host's (the engine ships `condition`), and runs are kept through a trait with a SQLite store and
one in memory. Started by hand in this release. Guide and a worked example: `docs/workflows.md`.
