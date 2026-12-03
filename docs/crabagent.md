# crabagent

`crabagent` is a minimal coding agent: a model (Claude through the Anthropic Messages API, or
any model behind an OpenAI-compatible Chat Completions server, see
[Model providers](#model-providers)) whose only tools are Sandcrab's 16 tools, running inside one ephemeral sandbox per session, on persistent
workspaces that survive across sessions. It is the V1 test harness. It drives the SDK the
way a real agent product would. Crate: [`crates/sandcrab-agent`](../crates/sandcrab-agent/README.md).

Backends, chosen explicitly with `--backend` (no default, never a fallback), compiled in exactly as in the
`sandcrab` CLI ([cli.md](cli.md)):

| `--backend` | Where | Isolation |
| --- | --- | --- |
| `docker` (alias `docker-dev`) | anywhere with Docker | hardened container, **shared host kernel** |
| `libkrun` (alias `krun`) | macOS Apple Silicon, Linux (KVM) | hardware isolated microVM; host-dir workspaces shared live over virtio-fs |
| `firecracker` (alias `fc`) | Linux x86_64 + `/dev/kvm` | hardware isolated microVM; workspaces are block drives copied in at spawn and synced back at exit |

A backend that is not compiled into the build (cargo features `docker`, `libkrun`, `firecracker`, all on by
default; the last two compile to nothing off their targets) is a "not compiled into this build" error. A compiled
backend whose prerequisites are missing is an error naming them (`sandcrab doctor --backend <name>` lists them).
`cloud-hypervisor` is not available yet. Before spawning, the session prints one line with the backend's declared
capabilities, for example:

```text
warning: backend `docker`: not hardware isolated (shared host kernel), not multi-tenant safe, live host-dir mounts, template disk_mb is not enforced
backend `libkrun`: hardware isolated (microVM), not multi-tenant safe, live host-dir mounts
```

The network policy behaves as in the CLI. On libkrun, `--network unrestricted` uses the pinned userspace netstack
installed by `sandcrab libkrun install` and is refused when it is missing (never TSI; the CLI's deprecated
`--libkrun-tsi` is not offered).

## Setup

Prerequisites are the same as the [README quickstart](../README.md#quickstart-linux--docker):
Docker, a static `crabd` (`scripts/build-crabd.sh`) and pinned template images
(`templates/build.sh`, which pins them on this host). For `--backend libkrun`, also run
`sandcrab libkrun install` once (signed helper, pinned libkrun, userspace netstack); for `--backend firecracker`,
see [hosting.md](hosting.md).

```sh
cargo build --release -p sandcrab-agent      # binary: target/release/crabagent
```

The API key comes from the environment or a `.env` file. Without `--env-file`, crabagent
uses the first `.env` from the current directory up to the repository root.

```sh
echo 'ANTHROPIC_API_KEY=sk-ant-...' >> .env
# Optional: the ssh target printed in port-forward hints
echo 'CRABAGENT_SSH_HOST=user@your-dev-host' >> .env
```

**Never commit `.env`.** It is in `.gitignore`. Debug output redacts its values. The
key never enters the sandbox: crabagent calls the API from the host. `ANTHROPIC_BASE_URL`
in the environment or `.env` overrides the API endpoint.

## Model providers

crabagent speaks two wire APIs, each through its own small client behind one boundary
(`LlmClient`); no provider framework is involved. The engine and its history are the same
on both.

| `--provider` | Wire API | Base URL | Key variable | Default model |
| --- | --- | --- | --- | --- |
| `anthropic` | Anthropic Messages | `https://api.anthropic.com` | `ANTHROPIC_API_KEY` | `claude-sonnet-5-5` |
| `openai-compatible` | OpenAI Chat Completions | none: `--base-url` is required | `OPENAI_API_KEY`, optional (a local server may need none) | none: `--model` is required |
| `opencode` | OpenAI Chat Completions (preset) | `https://opencode.ai/inference/openai/v1` | `OPENCODE_API_KEY` | `claude-sonnet-5-5` |
| `openrouter` | OpenAI Chat Completions (preset) | `https://openrouter.ai/api/v1` | `OPENROUTER_API_KEY` | none: `--model` is required |

```sh
# One OpenCode Console key (pay-as-you-go); every text model of the Console answers here
OPENCODE_API_KEY=... crabagent --provider opencode -w demo --backend docker
crabagent --provider opencode --model kimi-k3 -w demo --backend docker

# OpenRouter
crabagent --provider openrouter --model <vendor/model> -w demo --backend docker

# Any OpenAI-compatible server
crabagent --provider openai-compatible --base-url http://127.0.0.1:11434/v1 --model <id> \
  -w demo --backend docker
crabagent --provider openai-compatible --base-url https://llm.example/v1 --api-key-env MY_LLM_KEY \
  --model <id> -w demo --backend docker
```

For OpenAI-compatible providers the base URL ends with the version segment (`.../v1`);
crabagent appends `/chat/completions`. The OpenCode Go plan is served from
`https://opencode.ai/inference/go/openai/v1`: pass it with `--base-url`.

### Precedence

Each setting is settled on its own, in this order:

| Setting | 1. Flag | 2. Variable | 3. Otherwise |
| --- | --- | --- | --- |
| Provider | `--provider` | `CRABAGENT_PROVIDER` | The one of `ANTHROPIC_API_KEY`, `OPENCODE_API_KEY`, `OPENROUTER_API_KEY` that is set. More than one set: an error that asks for `--provider`. None: an error |
| Base URL | `--base-url` | `CRABAGENT_BASE_URL` (then `ANTHROPIC_BASE_URL`, for `anthropic` only) | The provider's |
| Key variable | `--api-key-env <VAR>` | `CRABAGENT_API_KEY_ENV` | The provider's |
| Model | `--model` | `CRABAGENT_MODEL` | The provider's default, if it has one |

Variables are read from the process environment, then from the `.env` file; an empty value
counts as unset. A base URL without a provider is an error: the URL does not say which API
it speaks. There is never a silent switch: when the provider follows from a key (other than
plain Anthropic, the behaviour before providers existed) or is not `anthropic`, the session
starts with a line on stderr such as

```text
crabagent: provider opencode (chosen because only $OPENCODE_API_KEY is set): https://opencode.ai/inference/openai/v1, model claude-sonnet-5-5, key from $OPENCODE_API_KEY
```

The key itself is never printed: it is held in a type whose `Debug` output is
`<redacted>`, sent only in the `Authorization: Bearer` header, and replaced by `<redacted>`
in any error text a server echoes it into. It does not appear in transcripts or events.

### What the OpenAI-compatible path translates

The history stays in the Anthropic shape; the client translates at its boundary.

| Engine (Anthropic shape) | Chat Completions |
| --- | --- |
| System prompt | First message, `role: "system"` |
| Tool `{name, description, input_schema}` | `{type: "function", function: {name, description, parameters}}` |
| User text | `role: "user"` |
| `image` block | `image_url` part (`data:` URL) |
| `tool_result` block | `role: "tool"` message with `tool_call_id`, text only. Images of a tool result follow in a `user` message |
| Assistant `text` blocks | `content` |
| Assistant `tool_use` blocks | `tool_calls[]`, `arguments` as a JSON string |
| `delta.content` | `text` block |
| `delta.tool_calls[]` pieces, by `index` | One `tool_use` block per call, arguments parsed when the message finishes. Arguments that are not a JSON object are answered with an error and the tool is not run |
| `delta.reasoning_content` or `delta.reasoning` | `thinking` block for display, without a signature; the field name is recorded in the block |
| `finish_reason` `stop` / `tool_calls` / `length` / `content_filter` | `end_turn` / `tool_use` / `max_tokens` / `refusal` |
| `usage.prompt_tokens`, `completion_tokens`, `prompt_tokens_details.cached_tokens` (also `cache_write_tokens`, `prompt_cache_hit_tokens`) | Uncached input, output, cache-read (and cache-write) tokens |
| `--effort` | `reasoning_effort` (`xhigh` and `max` become `high`) |
| `--max-tokens` | `max_tokens`, only when given |

### What degrades on the OpenAI-compatible path

- **Prompt-cache control.** No `cache_control` breakpoints are sent, so caching is whatever
  the server does on its own. `--cache-control` (`CRABAGENT_CACHE_CONTROL=1`) sends the same
  two breakpoints as the Anthropic client (system prompt, end of the history) as content
  parts, for servers that route them to a model with explicit caching. A server that rejects
  them answers with an error that names the field.
- **Thinking round-trip.** Reasoning is shown, stored and written to the transcript, but
  not sent back: there are no signatures, and servers disagree on whether they want it.
  `--echo-reasoning` (`CRABAGENT_ECHO_REASONING=1`) sends it back in the field it arrived in.
  A model that needs its reasoning verbatim across tool calls may work worse or refuse
  without it.
- **No adaptive thinking configuration, no beta headers, no server-side refusal fallback**
  (`--no-fallback` has no effect). A `content_filter` finish is reported as a refusal.
- **Tool calls start when the message is finished,** not block by block: this API does not
  mark the end of one call.
- **Tool-result images** arrive as a separate user message; a model without vision rejects
  them, and the engine then retries once without images, as it does on Anthropic.
- **Cost estimates** use Anthropic list prices by model id; a gateway's prices can differ,
  and models without a known price show tokens only.
- A session history written on one provider is not meant to be continued on another
  (`thinking` blocks from this path carry no signature).

### Errors

| Answer | Reported as | Retried |
| --- | --- | --- |
| 401 / 403 | `authentication_error` / `permission_error`, naming the variable the key came from | no |
| 402, or a credit, quota, billing or budget message on 400 / 403 / 429 | `insufficient_credits`: add credits or raise the budget | no |
| 404 or 400 about the model | `model_not_available`, naming the model and the base URL | no |
| Other 404 | `not_found_error`: check `--base-url` | no |
| 429 | `rate_limit_error`; `Retry-After` is honoured | yes |
| 400 / 422 | `invalid_request_error`; when the server names a field crabagent sent (`reasoning_effort`, `cache_control`, `max_tokens`, ...), the message names it and the flag to drop | no |
| 408, 409, 5xx, a cut stream, an in-stream overload | as on Anthropic | yes, with backoff |

### What is verified

No request of this path has been sent to a live server yet: the client is built from the
providers' documentation and tested against a loopback HTTP server with hand-written
fixtures (`tests/fixtures/openai-compatible/`, each marked as synthetic).

| | OpenCode Console | OpenRouter |
| --- | --- | --- |
| Base URL, `Authorization: Bearer`, model ids | from the docs (read 2026-12-03) | from the docs |
| Streamed tool call, argument assembly, `finish_reason` | not verified live | not verified live |
| Parallel tool calls | not verified live | not verified live |
| Usage in the stream, cached-token fields | not verified live | not verified live |
| Reasoning field name, echo requirement | not verified live | not verified live |
| `cache_control` parts accepted | not verified live | not verified live |
| Error bodies (bad key, unknown model, no credits, rate limit) | not verified live | not verified live |
| `x-opencode-session` header (sent by the `opencode` preset, one id per session) | from the docs | not applicable |
| A real `crabagent` run end to end | not verified | not verified |

To verify, run the probe with a key in the environment. It sends the same request shapes,
prints a summary and writes sanitized responses that can replace the synthetic fixtures:

```sh
OPENCODE_API_KEY=...   crates/sandcrab-agent/scripts/gateway-probe.sh opencode   <cheap model>
OPENROUTER_API_KEY=... crates/sandcrab-agent/scripts/gateway-probe.sh openrouter <cheap model>
```

## Usage

```sh
# Interactive REPL on a persistent workspace
crabagent -w myproj --backend docker

# One-shot task (exit 0 = done, 1 = not done, 130 = Ctrl-C)
crabagent -w myproj --backend docker -p "add a footer with a GitHub link"
echo "run the tests and fix failures" | crabagent -w myproj --backend docker -p -

# The live-check run: Vite site, read-only kit from the repo, a published dev port
crabagent --workspace landing --template ts-dev \
  --mount-host docs/site:/kit:ro --network unrestricted --port 5173 \
  --backend docker

# Hardware-isolated microVM on a Mac (or Linux): work on a host directory, live over virtio-fs
crabagent --template base --mount-host ~/code/myrepo:/workspace:rw --network disabled \
  --backend libkrun

# Several host directories: read-write ones to work in, read-only ones to read from.
# They land at /work/app, /work/lib and /work/design-system; /work/app is the working directory.
crabagent --backend libkrun --rw ~/code/app --rw ~/code/lib --ro ~/code/design-system
```

`SANDCRAB_BACKEND=<backend>` can replace the flag.

### REPL vs `-p`

| | REPL (no `-p`) | One-shot (`-p <task>` or `-p -` for stdin) |
| --- | --- | --- |
| Sandbox | Lives until `/exit` or Ctrl-D | Destroyed when the task ends, unless `--keep-alive` |
| Published ports | Reachable for the whole session | Reachable only while the task runs (the banner says so, and the model is told not to present the URL as live) |
| Exit code | 0 | 0 done, 1 not done (turn limit, refusal, API error, lost sandbox), 130 Ctrl-C |

REPL commands: `/exit` (or Ctrl-D) quits, destroys the sandbox and keeps the workspace;
`/reset` forgets the conversation and keeps the sandbox; `/ports` lists published ports;
`/cost` shows token usage and estimated cost; `/help`. Ctrl-C interrupts the current turn
(model call or running tools). REPL history is saved at `<state root>/crabagent_history`.

### `--keep-alive SECS`

Only with `-p`. After the task finishes, the sandbox and its published ports stay up for
`SECS` seconds so a preview URL is reachable. Ctrl-C ends the hold early. The model is
told the sandbox stays up and to leave its server running. Default `0` (destroy at once).
The hold is skipped when the run was interrupted or the sandbox was lost.

```sh
crabagent -w landing --port 5173 --network unrestricted --backend docker \
  -p "start the dev server on 5173" --keep-alive 600
```

## Flags

| Flag | Default | |
| --- | --- | --- |
| `-w, --workspace <name>` | none | Persistent workspace, created if missing, mounted read-write at `--cwd` (default `/workspace`) |
| `-t, --template <name>` | `ts-dev` | Sandbox template |
| `-m, --mount <ws>:<path>[:rw\|ro]` | none | Mount an existing workspace (default `rw`). Repeatable |
| `--mount-host <dir>:<path>[:ro\|rw]` | `ro` | Register a host directory as a workspace and mount it. Repeatable |
| `--rw <dir>[:<path>]` | guest path `/work/<dir name>` | Mount a host directory read-write. Repeatable |
| `--ro <dir>[:<path>]` | guest path `/work/<dir name>` | Mount a host directory read-only. Repeatable |
| `--cwd <path>` | `/workspace` with `-w`, else the first rw mount, else the template workdir | Working directory in the sandbox |
| `--network disabled\|unrestricted` | template's (`disabled` for all four) | Network policy |
| `--port <n>` | none | Publish a guest port on host `127.0.0.1:<random>`. Repeatable |
| `-e, --env KEY=VALUE` | none | Sandbox environment variable. Repeatable |
| `--backend docker\|libkrun\|firecracker` | none (required) | Only backends compiled into the build parse. Also `SANDCRAB_BACKEND` |
| `--allow-insecure` | off | **Deprecated no-op**, hidden from `--help`: prints a warning, no other effect. Same for `SANDCRAB_ALLOW_INSECURE` |
| `--state-dir <dir>` | `$SANDCRAB_HOME`, else `~/.sandcrab` | State root |
| `--templates-dir <dir>` | `./templates`, then `<state root>/templates` | Repeatable, first wins |
| `--crabd <path>` | `$SANDCRAB_CRABD`, else `<target dir>/<arch>-unknown-linux-musl/release/crabd` (target dir: `$CARGO_TARGET_DIR`, else `target/`) | Static `crabd` |
| `--provider anthropic\|openai-compatible\|opencode\|openrouter` | the one whose key is set | See [Model providers](#model-providers). Also `CRABAGENT_PROVIDER` |
| `--base-url <url>` | the provider's | Needs a provider. Also `CRABAGENT_BASE_URL` |
| `--api-key-env <VAR>` | the provider's | Name of the variable that holds the key. Also `CRABAGENT_API_KEY_ENV` |
| `--model <id>` | `claude-sonnet-5-5` (`anthropic`, `opencode`); none otherwise | Also `CRABAGENT_MODEL` |
| `--effort low\|medium\|high\|xhigh\|max` | model default | `output_config.effort`; `reasoning_effort` on OpenAI-compatible providers. Also `CRABAGENT_EFFORT` |
| `--max-tokens <n>` | `64000` on `anthropic`; not sent otherwise | Per model response |
| `--echo-reasoning` | off | OpenAI-compatible providers: send reasoning back. Also `CRABAGENT_ECHO_REASONING` |
| `--cache-control` | off | OpenAI-compatible providers: send `cache_control` breakpoints. Also `CRABAGENT_CACHE_CONTROL` |
| `--max-turns <n>` | `100` | Model calls per user turn |
| `--no-fallback` | off | Do not send the server-side refusal fallback (`anthropic` only) |
| `--transcript <path>` | `<state root>/transcripts/<session>.jsonl` | JSONL transcript |
| `-p, --prompt <task>` | REPL | One task; `-` reads it from stdin |
| `--keep-alive <secs>` | `0` | Requires `-p`; see above |
| `--env-file <path>` | first `.env` from cwd up to the repo root | Where the API key and the `CRABAGENT_*` variables are read |
| `--timings` | off | Print timing marks: start-up, sandbox spawn, and per turn the time to first token, each tool round trip and the harness overhead of every step |
| `-v` / `-vv` | off | Debug logs to stderr |

## Mounts

- `-w <name>` mounts the workspace read-write at `/workspace` (or `--cwd`).
- `--mount-host dir:/path[:ro|rw]` registers `dir` as a host-dir workspace named
  `host-<basename>` (suffix `-2`, `-3`... on name clashes) and mounts it, **read-only by
  default**. Running it again for the same canonical directory reuses the registration.
  Sandcrab never deletes a registered host directory.
- `--rw dir[:/path]` and `--ro dir[:/path]` are the short form of `--mount-host`: the mode
  comes from the flag and the guest path defaults to `/work/<directory name>`. With
  several of them, `--rw` mounts come before `--ro` mounts, each in command-line order;
  the first read-write mount of the session is the working directory unless `--cwd` (or
  `-w`) says otherwise. A directory that does not exist, and two host mounts that would
  land on the same guest path (two directories with the same name), are errors before
  anything starts; give one of them its own path, e.g. `--ro ~/other/app:/work/app-2`.
- Two mounts of any kind on one guest path are refused before the sandbox is spawned.
- **Overlap is refused.** A `--mount-host` directory that is inside another workspace's
  directory, or that contains one, is an error (nested workspaces are unsafe). The message
  says what to do instead: mount the parent workspace with `--mount <ws>:/parent:ro` and
  use the sub-path, or remove the inner workspace with `sandcrab workspace rm`.
- Read-only mounts are enforced by the backend (`Read-only file system`), and the system
  prompt marks them `READ-ONLY`.
- Between sessions you can change workspace files from the host, for example
  `sandcrab workspace put landing NOTES.md ./NOTES.md`. The next session sees the file.
  Host writes are refused while another process holds a read-write lease on the workspace.

## Ports and SSH tunnels

`--port 5173` publishes guest port 5173 on `127.0.0.1:<random host port>`. The banner
prints the address. Servers must listen on `0.0.0.0` and on that exact port (the system
prompt tells the model, e.g. `vite --host 0.0.0.0 --port 5173 --strictPort`). The host
port changes every session.

When you work on a remote host, the banner also prints a tunnel command:

```text
   port 127.0.0.1:32789 → 5173  (http://127.0.0.1:32789)
     tunnel: ssh -L 32789:127.0.0.1:32789 user@your-dev-host
```

The ssh target is `CRABAGENT_SSH_HOST` (environment or `.env`), else `$USER@<hostname>`.

## Caches

`$HOME` and everything outside the read-write mounts is reset every session. So that
`npm i`, `uv sync` or a Playwright browser download survive, crabagent points the package
caches into the workspace when the cwd is a read-write workspace mount:

- `XDG_CACHE_HOME=<cwd>/.cache` (pip / uv, Playwright on Linux)
- `npm_config_cache=<cwd>/.cache/npm`

The redirect applies to **Sandcrab-managed workspaces** (`-w`), not to registered host
directories (your own repos mounted with `--mount-host ... :rw`), so crabagent does not
write cache folders into them. `--env` overrides both variables. Templates that set an
explicit path in the image keep it (`render` sets `PLAYWRIGHT_BROWSERS_PATH`). The model is
told to keep `.cache` out of git and out of build output.

Other sandbox facts the system prompt states:

- `/tmp` may be `noexec` (it is on Docker): binaries and shared libraries cannot run
  from it. Use `$HOME` or the workspace (e.g. `export TMPDIR=$HOME/.tmp`).
- Core dumps are disabled on Docker (`ulimit -c` is 0), so crashing processes do not
  leave `core.*` files in the workspace.

## Images

The model can look at images. When `download` (or a `file_read` of a binary image file)
returns a PNG, JPEG, GIF or WebP (detected by magic bytes), crabagent sends it to the
model as an `image` content block inside the `tool_result`, next to a short text note.
The model never receives base64 as text:

- An image is attached only if it is intact and within the API's limits (5 MiB of base64
  per image, and a maximum pixel size per side). Otherwise the model gets a text summary.
- Other text files up to 64 KiB come back as text; any other file is summarised as size,
  sha256 and MIME type.
- Only the most recent few images stay in the conversation history. Older ones are
  replaced with placeholders, which keeps requests small.
- If the API rejects an image (HTTP 400), crabagent removes it and retries the request
  once.

Browsers: only the **`render`** template ships headless Chromium + Playwright
(`require('playwright')`, `chromium` on PATH). `ts-dev` has no browser. Use `-t render`
for tasks that need screenshots, or expect a Playwright download into the workspace cache
on the first run.

## Templates

| Template | Contents | Browser |
| --- | --- | --- |
| `base` | Debian 13 trixie-slim + core CLI utilities | no |
| `python-dev` | Python 3.15 + uv + ruff + pytest + mypy | no |
| `ts-dev` (default) | Node.js 26 + pnpm + bun + TypeScript + vitest + biome, plus Debian `python3` (no pip/venv) | no |
| `render` | Node + Playwright with bundled Chromium, ffmpeg, ImageMagick, Typst | **yes** |

## Transcripts

Every session writes JSONL to `--transcript`, default
`<state root>/transcripts/<session>.jsonl`. Events: `session_start` (system prompt, tools,
mounts, ports, model), `user`, `request` (new messages only), `response` (content, usage,
timing), `tool` (input, output, timing), `turn` (outcome, usage and the timing marks of
the turn), `interrupted`, `error`, `session_end` (last outcome, usage, cost). Transcripts
contain everything the model saw and wrote: treat them as sensitive and scan before sharing.

## How it works

- **Engine and front end.** The conversation lives in a session engine
  (`sandcrab_agent::engine`): one task per session owns the history and the sandbox. A
  front end sends it operations (`Prompt`, `Cancel`, `Reset`, `Close`) and reads an ordered
  stream of events (turn started, text and thinking deltas, tool call started and
  finished, usage, turn finished with its timing marks, errors). The REPL and `-p` are one
  consumer of that stream; the tests are another, with a fake model and a fake tool
  executor. The engine has no terminal code.
- **Start-up.** Mounts are checked first, so their errors are immediate. The sandbox is
  then spawned while the session starts: the prompt is ready and the first model request
  leaves without waiting for it, and only the first tool call waits. The banner is printed
  when the sandbox is up. One exception: with `--port` the system prompt names the host
  addresses, which exist only after the spawn, so the session waits for the sandbox.
- **Ctrl-C** cancels the turn: the model stream is dropped (nothing of that response is
  kept) and running tool calls are abandoned on the host side and answered as
  interrupted. A program already running in the sandbox is not stopped by this.
- **Timing marks** are always recorded and returned with every finished turn; `--timings`
  prints them (see below).
- Each tool definition maps to `{name, description, input_schema}`. A `tool_use` goes to
  `Sandbox::tool_dispatch(name, input)`; a reply of `{"error": {...}}` is marked
  `is_error`. Inputs that are not valid JSON, or cut off by `max_tokens`, get an error
  result and the tool is not run.
- All `tool_use` blocks in one response run concurrently; results return in call order.
- Requests stream over SSE with adaptive thinking. Prompt caching covers the system
  prompt, tools and the append-only history. Retries with backoff on 408, 409, 429, 5xx
  and `overloaded_error`.
- Each call prints one line (`▸ bash  npm run build  (1.2s, exit 0)`) and at most 8 output
  lines. The model receives the full, crabd-bounded output.

### `--timings`

```text
⏱ prompt ready 12 ms after process start
⏱ sandbox ready in 161 ms
⏱ turn 4.31 s  first token 640 ms (harness 0.35 ms, model 639 ms)  harness overhead 1.10 ms over 2 step(s)
⏱   step 1: 2.90 s  model 2.85 s  overhead 0.62 ms  tools 48 ms (bash 48 ms, file_read 3.10 ms)
⏱   step 2: 1.41 s  model 1.41 s  overhead 0.48 ms
```

(The numbers above show the format; they are not measurements.)

| Mark | Meaning |
| --- | --- |
| prompt ready | Process start to the REPL accepting input. With `-p`: `engine ready`, process start to the engine accepting the task |
| sandbox ready | Spawn request to a sandbox whose `crabd` answers |
| first token | Prompt accepted to the first streamed token. `harness` is our share (prompt accepted to request handed to the HTTP client, plus first byte to first decoded event); `model` is the rest: request in flight to first byte, then first event to first token |
| step | One model request and its tool calls. `model`: request sent to complete message, retries included. `tools`: first dispatch to last result (calls run side by side), then each call's round trip |
| overhead | Step wall time minus model time, tool time and the time the first tool call waited for the sandbox. What is left is the harness |
| waited for sandbox | Shown on the step whose tool calls had to wait for the spawn |

The same marks are in the `turn` record of the transcript, in microseconds.

## What the live check found

From [bench/live-check.md](bench/live-check.md) (Docker on a 2-vCPU VPS, model
`claude-sonnet-5-5`, three one-shot sessions building [the landing page](site/landing/index.html)):

- **Cost and time:** 36m36s, 170 model calls, 188 tool calls, **$4.51** total. Prompt
  caching carried it: cache reads were about 98 % of input tokens. Model time and tool
  time were about equal (1 094 s vs 1 100 s).
- **Reliability:** 0 tool errors, 0 timeouts, 0 API retries, no lost sandbox. Read-only
  mount, host mutation between turns and persistence across sessions all passed.
- **Fluidity:** startup and teardown under 1 s each (`spawn→ready` 351 ms, teardown 130 ms
  for a `ts-dev` sandbox with two mounts). Review feedback converged in one round.
- **Friction (most of it fixed since):** most of turn 1 went into installing a browser in
  `ts-dev` so the agent could check its own work, because images reached the model as
  base64 text. Images are now image blocks, caches persist in the workspace, `render`
  ships Chromium, `ts-dev` has `python3`, core dumps are off, `/tmp noexec` is documented,
  and `-p` no longer advertises a preview URL as live (`--keep-alive` exists for that).
- `bash` dominated (160 of 188 calls): the model prefers heredocs and `sed -i` over
  `file_write` / `file_edit`, and shell `grep` over the `grep` tool.

## Tests

```sh
cargo test -p sandcrab-agent                                  # unit tests, the engine on a fake model and a fake executor, the session on core's fake backend
cargo test -p sandcrab-agent --test engine harness_overhead -- --nocapture   # harness overhead numbers, no model and no sandbox
cargo test -p sandcrab-agent --test docker_e2e -- --ignored   # fake LLM against a real Docker sandbox
cargo test -p sandcrab-agent --test libkrun_e2e -- --ignored  # fake LLM in a libkrun microVM, host dir over virtio-fs
```
