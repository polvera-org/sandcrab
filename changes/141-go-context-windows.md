---
section: crab (formerly sandcrab-agent)
issues: [141]
---
On `opencode-go` the session's context window is the one Go's model list gives the model (about 1M tokens for
most models, 500k for `grok-4.7`), not the 128k family figure for `kimi*` and `deepseek*`, so Go sessions no longer
compact far too early. The live list is read once per process in the background (short timeout, never blocking or
failing a session); until then, or when it cannot be read, the built-in list, which carries the same windows,
answers. `--context-window` still wins, and other providers are unchanged.
