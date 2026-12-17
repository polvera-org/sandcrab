---
section: Breaking changes (upgrade notes)
issues: [142]
---
`crab` signs in with ChatGPT: `crab login chatgpt` (or `/login chatgpt`) opens the browser on OpenAI's sign-in
page, takes the answer on a one-time listener on 127.0.0.1 (5 minutes, the address is always printed too,
`--no-browser` for SSH), and saves crab's own tokens in `<state root>/agent/chatgpt.json` (mode 0600). Provider
`chatgpt` then runs on the OpenAI Responses API at `https://api.openai.com/v1` on your ChatGPT plan: tokens are
refreshed before they expire and once after a 401, the model is picked from the plan's list (no default), and a
plan usage limit is reported with its reset time. `crab logout chatgpt` (or `/logout chatgpt`) revokes the sign-in
and deletes the file. `crab acp` uses a saved sign-in; `crab serve` refuses `chatgpt`, as the Sign in with ChatGPT
terms (section 3.1) do not allow giving other programs an API on your plan. `--provider codex` and
`--allow-codex-token-reuse` are removed: `--provider codex` is an error that names `--provider chatgpt`, and a
stored session that ran on `codex` resumes on `chatgpt` with one notice.
