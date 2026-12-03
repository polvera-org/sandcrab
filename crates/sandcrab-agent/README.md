# crabagent

`crabagent` is a small coding-agent CLI in the style of pi-coding-agent. A model (Claude
through the Anthropic Messages API, or any model behind an OpenAI-compatible Chat
Completions server) works inside a Sandcrab sandbox. Its only tools are Sandcrab's 16
sandbox tools (`bash`, `file_read`, `file_write`, `file_edit`, `glob`, `grep`,
`process_start`, `process_poll`, ...), passed through 1:1 from `Sandbox::tool_definitions()`
and run with `Sandbox::tool_dispatch()`. Use it to see how smoothly an agent does real
development work in a sandbox.

- One ephemeral sandbox per session, destroyed on exit, on Ctrl-C and on panic.
- Persistent workspaces outlive sessions, so a second session sees the first one's work.
- Every request, response and tool call goes to a JSONL transcript, and the session ends
  with a token and cost summary.

## Quickstart

```sh
# Build crabd (musl) and the template images once; see the repo README / templates/build.sh
cargo build -p sandcrab-agent --release

# API key: environment variable or .env (searched from the current directory up to the repo root)
echo 'ANTHROPIC_API_KEY=sk-ant-...' >> .env
# Optional: the ssh target printed in port-forward hints
echo 'CRABAGENT_SSH_HOST=user@your-dev-host' >> .env
```

### Model providers

```sh
# One OpenCode Console key instead of an Anthropic key
echo 'OPENCODE_API_KEY=...' >> .env
crabagent --provider opencode -w demo --backend docker            # default model claude-sonnet-5-5
crabagent --provider opencode --model kimi-k3 -w demo --backend docker

# OpenRouter, or any OpenAI-compatible Chat Completions server
crabagent --provider openrouter --model <vendor/model> -w demo --backend docker
crabagent --provider openai-compatible --base-url http://127.0.0.1:11434/v1 --model <id> -w demo --backend docker
```

| Variable | |
| --- | --- |
| `CRABAGENT_PROVIDER` | `anthropic`, `openai-compatible`, `opencode`, `openrouter` (flag: `--provider`) |
| `CRABAGENT_BASE_URL` | API base URL (flag: `--base-url`); needs a provider |
| `CRABAGENT_API_KEY_ENV` | Name of the variable that holds the key (flag: `--api-key-env`) |
| `CRABAGENT_MODEL` | Model id (flag: `--model`) |
| `ANTHROPIC_API_KEY`, `OPENCODE_API_KEY`, `OPENROUTER_API_KEY`, `OPENAI_API_KEY` | The default key variable of `anthropic`, `opencode`, `openrouter`, `openai-compatible` |
| `CRABAGENT_ECHO_REASONING`, `CRABAGENT_CACHE_CONTROL` | `1` to turn on `--echo-reasoning` / `--cache-control` |

Precedence, for each setting on its own: the flag, then its `CRABAGENT_*` variable, then the
provider's default. Without a named provider, the one of `ANTHROPIC_API_KEY`,
`OPENCODE_API_KEY`, `OPENROUTER_API_KEY` that is set decides; more than one set is an error
that asks for `--provider`. A provider other than plain Anthropic is announced on stderr at
start, with its base URL and model, never with the key.

The OpenAI-compatible path translates the Anthropic-shaped history at the client boundary.
It has no prompt-cache control (opt in with `--cache-control`) and does not send reasoning
back (opt in with `--echo-reasoning`). **It has not been run against a live server yet**:
it is built from the providers' documentation and tested on a loopback server with
synthetic fixtures. `scripts/gateway-probe.sh` checks a real server and records sanitized
fixtures. Translation table, what degrades, error mapping and the verification table:
[docs/crabagent.md](../../docs/crabagent.md#model-providers).

### Landing-page run

```sh
crabagent --workspace landing --template ts-dev \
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
crabagent --template base --mount-host ~/code/myrepo:/workspace:rw --network disabled \
  --backend libkrun
```

The host directory is shared live over virtio-fs. The session prints the backend's capabilities
(hardware isolated or not, live host-dir mounts or copy-in) before it spawns.
`--backend firecracker` works the same on a Linux KVM host. See [docs/crabagent.md](../../docs/crabagent.md).

### Host directories: `--rw` and `--ro`

```sh
crabagent --backend libkrun --rw ~/code/app --rw ~/code/lib --ro ~/code/design-system
```

Each directory is mounted at `/work/<directory name>` (here `/work/app`, `/work/lib`,
`/work/design-system`); write `dir:/guest/path` to choose the path. `--rw` mounts are
read-write, `--ro` mounts read-only. The first read-write mount is the working directory
unless `--cwd` says otherwise. A missing directory, or two directories that would land on the
same guest path, is an error before anything starts. Both flags are short for `--mount-host`,
which stays.

### One-shot

```sh
crabagent -w landing --backend docker -p "add a footer with a GitHub link"
echo "run the tests and fix failures" | crabagent -w proj --backend docker -p -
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
| Ctrl-C | Interrupt the current turn (the model call or the running tools). |

## Options

| Flag | Default | |
| --- | --- | --- |
| `-w, --workspace <name>` | none | Persistent workspace, created if missing, mounted read-write at `--cwd`. |
| `-t, --template <name>` | `ts-dev` | Sandbox template. |
| `-m, --mount ws:/path[:rw\|ro]` | none | Mount an existing workspace. Repeatable. |
| `--mount-host dir:/path[:ro\|rw]` | `ro` | Register a host directory as a workspace and mount it. Repeatable. |
| `--rw dir[:/path]` | `/work/<dir name>` | Mount a host directory read-write. Repeatable. |
| `--ro dir[:/path]` | `/work/<dir name>` | Mount a host directory read-only. Repeatable. |
| `--cwd <path>` | `/workspace` with `-w`, else the first read-write mount | Working directory in the sandbox. |
| `--timings` | off | Print timing marks: start-up, sandbox spawn, time to first token, each tool round trip, harness overhead per step. |
| `--network disabled\|unrestricted` | template's | Network policy. |
| `--port <n>` | none | Publish a guest port on host loopback. Repeatable. |
| `-e KEY=VALUE` | none | Sandbox environment variable. |
| `--backend docker\|libkrun\|firecracker` | none | Backend; always explicit (no default, no fallback). `libkrun`: macOS Apple Silicon and Linux; `firecracker`: Linux. Also `SANDCRAB_BACKEND`. The old `--allow-insecure` / `SANDCRAB_ALLOW_INSECURE` opt-in is a deprecated no-op. |
| `--provider anthropic\|openai-compatible\|opencode\|openrouter` | the one whose key is set | Model provider. Also `CRABAGENT_PROVIDER`. |
| `--base-url <url>` | provider's | API base URL; needs a provider. Also `CRABAGENT_BASE_URL`. |
| `--api-key-env <VAR>` | provider's | Variable that holds the key. Also `CRABAGENT_API_KEY_ENV`. |
| `--model` | `claude-sonnet-5-5` (`anthropic`, `opencode`) | Also `CRABAGENT_MODEL`. |
| `--effort low\|medium\|high\|xhigh\|max` | model's | `output_config.effort`, or `reasoning_effort`. Also `CRABAGENT_EFFORT`. |
| `--echo-reasoning`, `--cache-control` | off | OpenAI-compatible providers only. |
| `--max-turns <n>` | `100` | Model calls per user turn. |
| `--max-tokens <n>` | `64000` on `anthropic`; not sent otherwise | Per response. |
| `--transcript <path>` | `~/.sandcrab/transcripts/<session>.jsonl` | JSONL transcript. |
| `--no-fallback` | off | Disable the server-side refusal fallback (`anthropic` only). |
| `-p, --prompt <task>` | REPL | Run a single task (`-` reads it from stdin). |
| `--keep-alive <secs>` | `0` | With `-p`: keep the sandbox and its ports up this long after the task (Ctrl-C ends it early). |
| `--env-file <path>` | first `.env` up to the repo root | Where the API key and the `CRABAGENT_*` variables are read from. |

## How it works

- **Engine.** The crate is a session engine (`sandcrab_agent::engine`, a library with no
  terminal code) and the `crabagent` front end on top of it. One task per session owns the
  history and the sandbox. A front end sends operations and reads an ordered stream of
  events; the REPL is one consumer, the tests are another.

  | Operation | |
  | --- | --- |
  | `Prompt { content }` | Start a user turn. One turn at a time. |
  | `Cancel` | Stop the running turn: the model stream is dropped, running tool calls are abandoned on the host side and answered as interrupted. |
  | `Reset` | Forget the conversation, keep the sandbox. |
  | `History` | A copy of the conversation, between turns. |
  | `Close` | End the session and destroy the sandbox. |
  | `Steer`, `Compact` | Reserved; answered with an error. |

  Events, each with the session id and a gapless sequence number: `Ready`, `SandboxReady` /
  `SandboxFailed`, `TurnStarted`, `BlockStarted`, `TextDelta`, `ThinkingDelta`,
  `BlockFinished`, `Retry`, `Usage`, `ToolCallStarted`, `ToolCallFinished` (result and
  timing), `Notice`, `Error`, `TurnFinished` (outcome, usage, timing marks, and what was in
  flight if the turn was cancelled), `HistoryReset`, `Closed`.
- **Model layer.** `LlmClient::send` returns a stream of events: each content block as soon
  as it is finished, then the complete message. It is the only boundary between the loop
  and a provider; the Anthropic client behind it is owned code (`llm/anthropic.rs`).
- **Start-up.** The sandbox is spawned while the session starts. The first model request
  does not wait for it; the first tool call does. With `--port` the session does wait,
  because the system prompt names the published host addresses.
- **Timing marks** are always recorded: process start to prompt ready, sandbox spawn, time
  to first token (harness and model shares), each tool round trip, and per step the harness
  overhead (wall time minus model time, tool time and the wait for the sandbox). They come
  with every `TurnFinished` event, go into the transcript, and `--timings` prints them.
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
- **Transcript.** The JSONL file records `session_start` (system prompt, tools, mounts),
  `user`, `request` (new messages only), `response` (content, usage, timing), `tool` (input,
  output, timing), `turn` (outcome, usage, timing marks), `interrupted`, `error` and
  `session_end` (usage and cost).

## Tests

```sh
cargo test -p sandcrab-agent                     # unit tests, the engine on a fake model + fake executor, the session on core's fake backend
cargo test -p sandcrab-agent --test engine harness_overhead -- --nocapture   # harness overhead numbers
cargo test -p sandcrab-agent --test docker_e2e -- --ignored   # fake LLM against a real Docker sandbox
cargo test -p sandcrab-agent --test libkrun_e2e -- --ignored  # fake LLM in a libkrun microVM, host dir over virtio-fs
```

Full guide (mounts, ports, caches, images, live-check findings): [docs/crabagent.md](../../docs/crabagent.md).
