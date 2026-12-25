# crab (crate `sandcrab-agent`)

`sandcrab-agent` is the Rust agent library behind `crab`: `AgentBuilder`, the session
engine, its ports and adapters.

## Embed the agent in Rust

Start with the [Rust embedding tutorial](../../docs/embedding.md): dependency source,
the offline `review_session` example
(`cargo run -p sandcrab-agent --example review_session`), caller tools, resume, and
replacing one provider (file store, context factory, memory). For the complete
provider matrix read [ownership](../../docs/ownership.md); for journal and context
semantics, [sessions](../../docs/sessions.md).

The [AgentBuilder module](src/builder.rs) is the API map and
[agent-ports.md](../../docs/design/agent-ports.md#embedding-a-session) is the as-built
design. Another offline example is `memory_provider`. The
[mixed-provider test](tests/builder_engine.rs) replaces all six ports together.

## Run the CLI

The binary is `crab` since 0.5.0. It was `sandcrab-agent` in 0.4.x (still a binary through 0.5.x) and `crabagent`
before 0.4.0 (the binary and the `CRABAGENT_*` variables are gone). This crate, its Cargo package and the
`SANDCRAB_AGENT_*` variables keep their names ([Names](../../docs/crab.md#names)).

`crab` is a small coding-agent CLI in the style of pi-coding-agent. A model (Claude
through the Anthropic Messages API, any model behind an OpenAI-compatible Chat
Completions server, the OpenCode Go plan, or your ChatGPT plan) works inside a Sandcrab sandbox. Its only tools are Sandcrab's 16
sandbox tools (`bash`, `file_read`, `file_write`, `file_edit`, `glob`, `grep`,
`process_start`, `process_poll`, ...), passed through 1:1 from `Sandbox::tool_definitions()`
and run with `Sandbox::tool_dispatch()`. Use it to see how smoothly an agent does real
development work in a sandbox.

- One ephemeral sandbox per session, destroyed on exit, on Ctrl-C and on panic.
- Persistent workspaces outlive sessions, so a second session sees the first one's work.
- Every session is saved to an append-only journal of the exact API messages, so it can be
  resumed in a new sandbox (`--continue`, `--resume <id>`); it ends with a token and cost
  summary.
- `AGENTS.md` / `CLAUDE.md` at the root of mounted host directories are given to the model
  with the first prompt. A mounted repository can therefore steer the agent.

## Quickstart

```sh
# Build crabd (musl) and the template images once; see the repo README / templates/build.sh
cargo build -p sandcrab-agent --release

# Zero config: work on the current directory (mounted read-write at /work/<name>), on the
# platform's backend (libkrun on Apple Silicon macOS, Docker elsewhere). With no key set,
# crab offers /login: pick a provider, paste a key, it is checked and saved (mode 0600).
cd ~/code/app && crab

# Or the API key from an environment variable or .env (searched from the current directory
# up to the repo root); flags and variables always come before saved settings
echo 'ANTHROPIC_API_KEY=sk-ant-...' >> .env
# Optional: the ssh target printed in port-forward hints
echo 'SANDCRAB_AGENT_SSH_HOST=user@your-dev-host' >> .env
```

### Model providers

```sh
# One OpenRouter key instead of an Anthropic key (both models checked live with the gateway probe)
echo 'OPENROUTER_API_KEY=...' >> .env
crab --provider openrouter --model openai/gpt-5.4-nano -w demo --backend docker
crab --provider openrouter --model anthropic/claude-haiku-5.5 -w demo --backend docker

# The OpenAI API over Responses (not verified live)
OPENAI_API_KEY=... crab --provider openai --model gpt-5.4-mini -w demo --backend docker

# Any OpenAI-compatible Chat Completions server
crab --provider openai-compatible --base-url http://127.0.0.1:11434/v1 --model <id> -w demo --backend docker
```

| Variable | |
| --- | --- |
| `SANDCRAB_AGENT_PROVIDER` | `anthropic`, `openai-compatible`, `opencode-go` (`opencode` is read as it), `openrouter`, `subq`, `openai`, `chatgpt` (flag: `--provider`; `codex` was removed) |
| `SANDCRAB_AGENT_WIRE_API` | `chat` or `responses`, for `openai-compatible` (flag: `--wire-api`) |
| `SANDCRAB_AGENT_REASONING_SUMMARY` | `0`: do not ask for reasoning summaries on the Responses API |
| `SANDCRAB_AGENT_BASE_URL` | API base URL (flag: `--base-url`); needs a provider |
| `SANDCRAB_AGENT_API_KEY_ENV` | Name of the variable that holds the key (flag: `--api-key-env`) |
| `SANDCRAB_AGENT_MODEL` | Model id (flag: `--model`); required for every provider but `anthropic` |
| `ANTHROPIC_API_KEY`, `OPENCODE_API_KEY`, `OPENROUTER_API_KEY`, `SUBQ_API_KEY`, `OPENAI_API_KEY` | The default key variable of `anthropic`, `opencode-go`, `openrouter`, `subq`, and of `openai` and `openai-compatible` |
| `SANDCRAB_AGENT_ECHO_REASONING`, `SANDCRAB_AGENT_CACHE_CONTROL` | `1` / `0` for `--echo-reasoning` / `--cache-control` |

Precedence, for each setting on its own: the flag, then its `SANDCRAB_AGENT_*` variable, then the
provider's default. Without a named provider, the one of `ANTHROPIC_API_KEY`,
`OPENCODE_API_KEY`, `OPENROUTER_API_KEY`, or `SUBQ_API_KEY` that is set decides; more than one set is an error
that asks for `--provider`. A provider other than plain Anthropic is announced on stderr at
start, with its base URL and model, never with the key.

The OpenAI-compatible path translates the Anthropic-shaped history at the client boundary.
Prompt-cache breakpoints (`--cache-control`) and sending reasoning back (`--echo-reasoning`)
are per-provider options: on for `openrouter` (cache control with an `anthropic/` model),
off elsewhere. A session records its provider, and a resume on another provider is refused.

Checked live against OpenRouter on 2026-12-03 (streamed and parallel tool calls, usage with
cache reads, cache writes and cost, reasoning fields, the unknown-model error); the recorded
responses are replayed by the tests. OpenCode Go is built from its documentation and a recording of its live
model list; a real `crab` run end to end on that path is not recorded.
`scripts/gateway-probe.sh` checks a server and records sanitized fixtures.

`--provider openai` speaks the OpenAI Responses API with `OPENAI_API_KEY` (also
`--provider openai-compatible --wire-api responses` for another server): function calls,
encrypted reasoning items sent back by default. It is built from the documentation and
tested on synthetic fixtures only, **not verified live**; `scripts/responses-probe.sh` is
there for that check. `--provider opencode-go` is the OpenCode Go subscription (`OPENCODE_API_KEY` from a
workspace with Go, default model `kimi-k3.1-pro`; `/usage` and `crab usage` print its meters).
`--provider chatgpt` runs on your ChatGPT plan through crab's own Sign in with ChatGPT
(`crab login chatgpt`; not available in `crab serve`). The old `--provider codex`, which reused the Codex
CLI's stored sign-in against OpenAI's published terms, is removed. See
[docs/design/agent-providers.md](../../docs/design/agent-providers.md). Translation
table, what degrades, error mapping and the full verification table:
[docs/crab.md](../../docs/crab.md#model-providers).

## Landing-page run

```sh
crab --workspace landing --template ts-dev \
  --mount-host docs/site:/kit:ro --network unrestricted --port 5173 \
  --backend docker
```

What this command sets up:

- The workspace `landing` is created if it does not exist and mounted read-write at
  `/workspace`, which is also the working directory.
- `docs/site` is registered as a host-dir workspace (`host-site`, reused on later runs) and
  mounted read-only at `/kit`. The 3D kit lives at `/kit/3d`; see `docs/site/3d/README.md`.
- Guest port 5173 is published on `127.0.0.1:<random>`. The banner prints the exact address
  and an `ssh -L` command for reaching it from your laptop.

Example task: *"Build a landing page for Sandcrab in /workspace with Vite. Use the 3D kit at
/kit/3d (copy what you need, it is read-only). Start the dev server on port 5173."*

Run it again later with `--workspace landing` and the new session continues from the
previous session's files.

### On a microVM (libkrun)

```sh
sandcrab libkrun install    # once: signed helper, pinned libkrun, userspace netstack
crab --template base --mount-host ~/code/myrepo:/workspace:rw --network disabled \
  --backend libkrun
```

The host directory is shared live over virtio-fs. The session prints the backend's capabilities
(hardware isolated or not, live host-dir mounts or copy-in) before it spawns.
`--backend firecracker` works the same on a Linux KVM host. See [docs/crab.md](../../docs/crab.md).

### Host directories: `--rw` and `--ro`

```sh
crab --backend libkrun --rw ~/code/app --rw ~/code/lib --ro ~/code/design-system
```

Each directory is mounted at `/work/<directory name>` (here `/work/app`, `/work/lib`,
`/work/design-system`); write `dir:/guest/path` to choose the path. `--rw` mounts are
read-write, `--ro` mounts read-only. The first read-write mount is the working directory
unless `--cwd` says otherwise (with none, the first mount is). A missing directory, or two directories that would land on the
same guest path, is an error before anything starts. Both flags are short for `--mount-host`,
which stays.

### Sessions: `--continue`, `--resume`

```sh
crab sessions                                   # stored sessions, newest first (also: sessions list)
crab sessions title 20261202-101500-ab12cd "Fix the login form"   # or --clear
crab sessions delete 20261202-101500-ab12cd     # journal, events and summary
crab --backend libkrun --continue               # the last session started from this directory
crab --backend libkrun --resume 20261202-101500-ab12cd
```

A resume replays the stored conversation into a new sandbox with the mounts the session was
started with (the model is told the sandbox is new). Mounts given on the command line that
differ from the stored ones are refused unless `--override-mounts` is passed; a stored host
directory that no longer exists is an error. A session in use by another `crab` is
neither titled nor deleted. Journals live in `<state root>/agent/sessions/<id>.jsonl`, with a
listing summary in `<id>.meta.json` beside each, owner-only. Builds before titles refuse to
resume a titled session. Format, crash behaviour and the rules
for instruction files: [docs/crab.md](../../docs/crab.md#sessions-and-resume).

### One-shot

```sh
crab -w landing --backend docker -p "add a footer with a GitHub link"
echo "run the tests and fix failures" | crab -w proj --backend docker -p -
```

The exit code is `0` when the model finished, `1` when it did not (turn limit, refusal, API
error or lost sandbox) and `130` on Ctrl-C.

### REPL commands

| Command | Effect |
| --- | --- |
| `/exit` (or Ctrl-D) | Quit. The sandbox is destroyed; the workspace stays. |
| `/reset` | Forget the conversation and keep the same sandbox. |
| `/ports` | List published ports. |
| `/cost` | Show token usage and estimated cost so far. |
| `/login [provider]` | Save an API key (`chatgpt`: sign in with ChatGPT in the browser instead): checked with one request that spends no tokens, saved with mode 0600 under the state root; the provider becomes the default. A refused key is not saved. |
| `/model [text]` | Pick the model from the provider's list; used from the next request, saved as that provider's default. |
| `/logout [provider]` | Remove a saved key, or revoke the ChatGPT sign-in. |
| `/usage` | The OpenCode Go plan's usage meters (`crab usage` outside a session). |
| Ctrl-C | Interrupt the current turn (the model call or the running tools). |

## Options

`crab config` shows the saved defaults; `crab config set backend|provider <value>`
and `crab config unset backend|provider` change them. `crab acp` reads none of them.

| Flag | Default | |
| --- | --- | --- |
| `[DIR]` | the current directory, when nothing else is mounted | Host directory mounted read-write as the working directory (`crab .`). |
| `-w, --workspace <name>` | none | Persistent workspace, created if missing, mounted read-write at `--cwd`. |
| `-t, --template <name>` | `ts-dev`; on a resume, the session's | Sandbox template. |
| `-m, --mount ws:/path[:rw\|ro]` | none | Mount an existing workspace. Repeatable. |
| `--mount-host dir:/path[:ro\|rw]` | `ro` | Register a host directory as a workspace and mount it. Repeatable. |
| `--rw dir[:/path]` | `/work/<dir name>` | Mount a host directory read-write. Repeatable. |
| `--ro dir[:/path]` | `/work/<dir name>` | Mount a host directory read-only. Repeatable. |
| `--cwd <path>` | `/workspace` with `-w`, else the first read-write mount, else the first mount | Working directory in the sandbox. |
| `--timings` | off | Print timing marks: start-up, sandbox spawn, time to first token, each tool round trip, harness overhead per step. |
| `--context-report` | off | Print the fixed prefix of an `acp --host-sandbox` session in the current directory (system prompt and tool definitions, part by part, with bytes and the agent's token estimate), then exit. No sandbox, no model call. Refuses `-p`, `--resume`, `--continue`, a subcommand, and the flags that shape a session's prefix (a `DIR`, `--rw`, `--ro`, `--cwd`, `--workspace`, `--mount`, `--mount-host`, `--template`, `--network`): the report is for the current directory only. |
| `--network disabled\|unrestricted` | template's | Network policy. |
| `--port <n>` | none | Publish a guest port on host loopback. Repeatable. |
| `-e KEY=VALUE` | none | Sandbox environment variable. |
| `--backend docker\|libkrun\|firecracker` | the saved default, else libkrun on Apple Silicon macOS, Docker elsewhere | Backend; printed at start, and one that is not ready ends the run (never a fallback). `libkrun`: macOS Apple Silicon and Linux; `firecracker`: Linux. Also `SANDCRAB_BACKEND`. The old `--allow-insecure` / `SANDCRAB_ALLOW_INSECURE` opt-in is a deprecated no-op. |
| `--provider anthropic\|openai-compatible\|opencode-go\|openrouter\|subq\|openai\|chatgpt` | the one whose key is set (never `openai` or `chatgpt`), else the saved default | Model provider. Also `SANDCRAB_AGENT_PROVIDER`. |
| `--wire-api chat\|responses` | `chat` | `openai-compatible` only. Also `SANDCRAB_AGENT_WIRE_API`. |
| `--base-url <url>` | provider's | API base URL; needs a provider. Also `SANDCRAB_AGENT_BASE_URL`. |
| `--api-key-env <VAR>` | provider's | Variable that holds the key. Also `SANDCRAB_AGENT_API_KEY_ENV`. |
| `--model` | the one saved by `/model`, else `claude-sonnet-5-5` on `anthropic`; required otherwise | Also `SANDCRAB_AGENT_MODEL`. |
| `--effort low\|medium\|high\|xhigh\|max` | model's | `output_config.effort`, or `reasoning_effort`. Also `SANDCRAB_AGENT_EFFORT`. |
| `--echo-reasoning[=true\|false]`, `--cache-control[=true\|false]` | on for `openrouter` (cache control: with an `anthropic/` model), off otherwise | OpenAI-compatible providers only. |
| `--max-turns <n>` | `100` | Model calls per user turn. |
| `--max-tokens <n>` | `64000` on `anthropic`; not sent otherwise | Per response. |
| `--resume <id>` | none | Continue a stored session in a new sandbox with its mounts. |
| `--continue` | off | Continue the most recent session with the mounts given, else the one started from the current directory. |
| `--override-mounts` | off | With `--resume` / `--continue`: accept mounts that differ from the stored ones. |
| `--no-fallback` | off | Disable the server-side refusal fallback (`anthropic` only). |
| `-p, --prompt <task>` | REPL | Run a single task (`-` reads it from stdin). |
| `--keep-alive <secs>` | `0` | With `-p`: keep the sandbox and its ports up this long after the task (Ctrl-C ends it early). |
| `--env-file <path>` | first `.env` up to the repo root | Where the API key and the `SANDCRAB_AGENT_*` variables are read from. |

## How it works

- **Engine.** The crate is a session engine (`sandcrab_agent::engine`, a library with no
  terminal code) and the `crab` front end on top of it. One task per session owns the
  history and the sandbox. A front end sends operations and reads an ordered stream of
  events; the REPL is one consumer, the tests are another.

  | Operation | |
  | --- | --- |
  | `Prompt { content }` | Start a user turn. One turn at a time. |
  | `Continue` | Start a turn from the user message the history already ends with (for example a batch of tool results), without a new prompt (`EngineHandle::continue_turn`). Rejected with an `Error` event and no turn when the history does not end in a user message, or while a turn runs. |
  | `Cancel` | Stop the running turn. The model stream is dropped. Running tool calls are told to stop where they run: a `bash` command and every process it started are stopped in the sandbox, and its result is what it had printed, marked `"cancelled": true`. The engine waits `cancel_wait` (default 2 s) for that; a call that has not returned by then is dropped and answered as interrupted, and `TurnFinished` lists it as `unconfirmed`. A second `Cancel` ends the wait at once. |
  | `Reset` | Forget the conversation, keep the sandbox. |
  | `History` | A copy of the conversation, between turns. |
  | `Close` | End the session and destroy the sandbox, without waiting for a running turn. Bounded: at most 4 s for a sandbox that is still starting and 4 s for the destroy; past that the error is reported and the teardown goes on in the background. |
  | `ToolResult { id, output, is_error }` | The answer to a call of one of the caller's own tools (`EngineConfig::caller_tools`), which the engine announced with `ToolCallWaiting` and does not run. A string `output` goes to the model as it is. A call waits `caller_tool_timeout` (default 300 s), then is answered as a `caller_tool_timeout` error the model sees and the turn goes on; `Cancel` and `Close` end the wait at once. A round of only such calls does not wait for the sandbox. An answer no call waits for is answered with an error. |
  | `Steer { content, reply }` | A user message for the running turn (`EngineHandle::steer`). It joins the conversation after the results of the running tool calls; if the model answers without a tool call first, the turn runs one more step with it. Messages waiting for the same point are taken together, in order. `reply` says once what happened. `Taken`: it is in the conversation, and shares the fate of the turn's prompt. `NotTaken`: it is not and never will be, because it is blank, no turn was running, or the turn was cancelled, failed or reached a limit (`max_turns`, the budget) first. |
  | `Compact` | Compact the conversation now, between turns. |

  Events, each with the session id and a gapless sequence number: `Ready`, `SandboxReady` /
  `SandboxFailed` / `SandboxStopped` (an idle sandbox was stopped), `TurnStarted`, `BlockStarted`, `TextDelta`, `ThinkingDelta`,
  `BlockFinished`, `Retry`, `Usage`, `ToolCallStarted`, `ToolCallWaiting` (a caller tool
  call), `ToolCallFinished` (result and timing), `Notice`, `Error`, `TurnFinished` (outcome, usage, timing marks, and what was in
  flight if the turn was cancelled), `HistoryReset`, `Closed`.

  A lazy executor (`SandboxExecutor::lazy`, given a `SandboxSpawner`) starts no sandbox with
  the session: the first round with a call that runs in the sandbox starts it (calls that
  wait together share one spawn) and the turn reports it with `SandboxReady`, or ends with
  `SandboxLost` after `SandboxFailed`. Text, caller-tool and MCP rounds never start one. With
  `EngineConfig::sandbox_idle_timeout`, the sandbox is stopped once no turn has run for that
  long (never during a turn), `SandboxStopped` says so, and the next prompt tells the model
  that processes and everything outside the mounts are gone; its next sandbox call starts a
  new sandbox. A sandbox still starting at that point (a cancelled turn's) is kept and tried
  again a timeout later. The command line and `crab acp` still start theirs up front.
- **Model layer.** `LlmClient::send` returns a stream of events: each content block as soon
  as it is finished, then the complete message. It is the only boundary between the loop
  and a provider; the Anthropic client behind it is owned code (`llm/anthropic.rs`).
- **Start-up.** The sandbox is spawned while the session starts. The first model request
  does not wait for it; the first tool call does. With `--port` the session does wait,
  because the system prompt names the published host addresses.
- **Timing marks** are always recorded: process start to prompt ready, sandbox spawn, time
  to first token (harness and model shares), each tool round trip, and per step the harness
  overhead (wall time minus model time, tool time and the wait for the sandbox). They come
  with every `TurnFinished` event, go into the session's journal, and `--timings` prints them.
- **Session store** (`sandcrab_agent::store`). The engine is the only writer of the journal.
  It commits the history once per turn, right before `TurnFinished`: one `turn` record with
  `base` (how many earlier messages stay) and the exact API messages after them, which also
  covers the turns that rewrite earlier messages (image elision, a rejected image, a
  rollback). `EngineConfig` takes the stored history, usage totals, turn counter and session
  id to continue from. The record types are `Serialize` / `Deserialize` and carry wall-clock
  timestamps; the in-process `Event` keeps its `Instant`s and is not serialised.
- **Project instructions** (`sandcrab_agent::instructions`). Read on the host at start,
  capped (32 KiB a file, 96 KiB a session, with a note where a file was cut), and placed in
  front of the first user message. The system prompt holds nothing that changes.
- **Tools.** Each `ToolDefinition` maps to `{name, description, input_schema}` with
  `eager_input_streaming: true`. A `tool_use` goes to `tool_dispatch(name, input)`, and the
  JSON reply goes back as a `tool_result` with string content. Images from `download` (or a
  binary `file_read` of an image) are attached as `image` blocks instead of base64 text. The result is marked
  `is_error` when the reply is `{"error": {...}}`. Inputs that are not valid JSON, or were
  cut off by `max_tokens`, get an error result and the tool is not run.
- **Parallel calls.** All `tool_use` blocks in one response run concurrently. Their results
  go back in a single user message, in call order.
- **API.** `LlmClient` is the only boundary to a model provider: the Anthropic client, the
  OpenAI-compatible Chat Completions client (`src/llm/openai_chat/`, which translates the
  history in both directions) and the scripted fake implement it. Credentials come through a
  `TokenSource` (a static key today). On Anthropic, requests are streamed over SSE with adaptive thinking (`display: "updates"`, so
  the model's short progress notes show up dimmed). Prompt caching covers the system prompt
  plus tools and the growing history. Refusals fall back server-side (`fallbacks:
  "default"`). Failed requests are retried with backoff on 408, 409, 429, 5xx and
  `overloaded_error`. The history is append-only, so cached prefixes and thinking blocks
  stay valid between requests.
- **Display.** Each call prints one line, for example `▸ bash  npm run build  (1.2s, exit 0)`,
  followed by at most 8 lines of output. The model still receives the full output, which
  crabd has already bounded.

## Tests

```sh
cargo test -p sandcrab-agent                     # unit tests, the engine on a fake model + fake executor, the session on core's fake backend
cargo test -p sandcrab-agent --test engine harness_overhead -- --nocapture   # harness overhead numbers
cargo test -p sandcrab-agent --test sessions     # session store: round trip, crash-cut journal, resume, mounts, instruction files
cargo test -p sandcrab-agent --test acp          # ACP mode: the binary on pipes, loopback model and MCP server
cargo test -p sandcrab-agent --test docker_e2e -- --ignored   # fake LLM against a real Docker sandbox
cargo test -p sandcrab-agent --test libkrun_e2e -- --ignored  # fake LLM in a libkrun microVM, host dir over virtio-fs
```

`crab acp` serves the Agent Client Protocol on stdio for a host program (sessions,
modes, permission requests, MCP servers over HTTP):
[docs/crab.md](../../docs/crab.md#acp-mode).

`crab serve` serves the OpenAI Responses API on a private Unix socket, or on a
loopback TCP port behind a bearer token. It has one session per conversation, host mounts
only below `--allowed-roots`, and session routes:
[docs/crab.md](../../docs/crab.md#serve-mode).

Full guide (mounts, ports, caches, images, live-check findings): [docs/crab.md](../../docs/crab.md).
