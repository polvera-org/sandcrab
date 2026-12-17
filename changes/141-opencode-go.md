---
section: Breaking changes (upgrade notes)
issues: [141]
---
The `opencode` provider (OpenCode Console, pay as you go) is replaced by `opencode-go` (OpenCode Go, Chat Completions
at `https://opencode.ai/inference/go/openai/v1`). `OPENCODE_API_KEY` is still the key and alone still picks the
provider, and the default model is `kimi-k3.1-pro`, so `OPENCODE_API_KEY=... crab` works without `--model`. Every
request carries an `x-opencode-session` header, stable for a session and new for the next. `--provider opencode`, a
saved default, a saved key and a stored session journal under the old name are read as `opencode-go` with one line on
stderr, and the files are rewritten under the new name on the next save; the Console is no longer a preset
(`--provider openai-compatible --base-url https://opencode.ai/inference/openai/v1`). A 403 `EntitlementError` says the
key's workspace has no OpenCode Go subscription. `/login` lists "OpenCode Go". `/model` lists the models of `GET
/inference/go/v1/models` with context and prices (read on demand, kept for the process, the built-in list with one
line when it cannot be read), and `/usage` and `crab usage` print the rolling, weekly and monthly meters of the plan
(the other providers answer "not available").
