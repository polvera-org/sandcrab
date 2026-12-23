# crab

`crab` is Sandcrab's coding agent: a model (Claude through the Anthropic Messages API, any model behind an
OpenAI-compatible Chat Completions or Responses server, the OpenCode Go plan, or your ChatGPT plan; see
[Model providers](#model-providers)) whose tools are Sandcrab's own, running inside one ephemeral sandbox per
session, on persistent workspaces that survive across sessions. It is the agent built on the execution SDK, with
three front ends: the terminal (REPL or one-shot), `crab acp` for a host program such as an editor, and `crab
serve` for an HTTP client. Crate: [`crates/sandcrab-agent`](../crates/sandcrab-agent/README.md) (the Cargo
package and its directory keep the name `sandcrab-agent`).

## Quick start

**Install.** On Linux (x86_64 or arm64, glibc 2.39+) or macOS (Apple Silicon), the release installer links
`sandcrab`, `crab`, `sandcrab-agent` and `sandcrab-krun` into `~/.local/bin`. From a checkout, build it instead:

```sh
curl -fsSL https://raw.githubusercontent.com/polvera-org/sandcrab/main/scripts/install.sh | sh
cargo build --release -p sandcrab-agent      # target/release/crab
```

**Credentials.** Put the provider's key in the environment or a `.env` file, or save it once with
`crab login` (or `/login` in a session): [Saved settings and `/login`](#saved-settings-and-login). The `crab`
process on the host uses it; the key never enters the sandbox.

**Backend.** `--backend` (or `SANDCRAB_BACKEND`) wins, then the saved default, then the platform's: **libkrun on
Apple Silicon macOS, Docker elsewhere**. The choice and its capabilities are printed at start; a backend that is
not ready ends the run, and there is never a fallback ([Zero-config start](#zero-config-start),
[Backends](#backends)).

Before the first `crab` command, what it may touch:

- **Filesystem.** With no mount, workspace or resume, the current directory is mounted read-write at
  `/work/<directory name>` and nothing else is. What the agent writes there is written to your files;
  everything outside the mounts, live processes included, is discarded with the sandbox. `AGENTS.md` and
  `CLAUDE.md` at the root of a mounted directory are read into the conversation, so a mounted repository can
  steer the agent ([Project instruction files](#project-instruction-files)).
- **Network.** The sandbox has the template's policy: `disabled` for all four templates unless
  `--network unrestricted` is given. `--port` publishes a guest port on host loopback. An ACP host's MCP
  servers are reached from the agent process, not from the sandbox.

**First task.** Interactive, or one task and exit:

```sh
cd ~/code/app
crab                                        # REPL in the current directory
crab -p "add a footer with a GitHub link"    # one task: exit 0 done, 1 not done, 130 Ctrl-C
```

**Resume.** Every session is journaled under `<state root>/agent/sessions` (`~/.sandcrab` by default):

```sh
crab --continue        # the most recent session started from this directory
crab --resume <id>     # or a named one (`crab sessions` lists them)
```

A resume starts a new sandbox with the stored mounts. What survives a close, a restart and a resume is in
[sessions.md](sessions.md); the commands are in [Sessions and resume](#sessions-and-resume).

## Names

The program is `crab` since 0.5.0. It had two other names:

- **`sandcrab-agent`** (0.4.x). Still a binary of the same program through 0.5.x (cargo builds both; a release
  archive holds a `sandcrab-agent` link to `crab` and `install.sh` links both names). `--version` and `--help`
  follow the name it was started by: `sandcrab-agent --version` prints `sandcrab-agent <version>`, and
  the process says once on stderr that the name is now `crab`. The static musl release ships under both archive
  names, `crab-<version>-<arch>-unknown-linux-musl.tar.gz` and
  `sandcrab-agent-<version>-<arch>-unknown-linux-musl.tar.gz`, the same binary in each. The `serve` model alias
  is `crab`, and `sandcrab-agent` is still accepted.
- **`crabagent`** (before 0.4.0). The binary is gone, no `crabagent-*` archive is built any more, and the
  `CRABAGENT_*` variables are **no longer read**: a `CRABAGENT_X` that is still set, in the environment or in a
  `.env` file, is ignored, and one line on stderr names each one with the `SANDCRAB_AGENT_X` to use instead.
  A host program that pins `crabagent-*` archives must move to `crab-*`.

What did not change: the variables are `SANDCRAB_AGENT_*` (the prefix was not renamed), and the state on disk
did not move (`<state root>/agent/`: saved keys, settings and sessions keep working; REPL history is
`<state root>/crabagent_history`). What now says `crab`: ACP `agentInfo.name`, the HTTP `User-Agent`
(`crab/<version>`), the MCP `clientInfo.name`, the `originator` header of the `chatgpt` provider, the system
prompt's "You are crab", and the prefix of what the agent prints to stderr.

## Backends

Compiled in exactly as in the `sandcrab` CLI ([cli.md](cli.md)). The command line uses `--backend`
(or `SANDCRAB_BACKEND`), else the saved default (`crab config set backend <name>`), else the platform's:
**libkrun on Apple Silicon macOS, Docker elsewhere**. The choice is printed at start, and a backend that is not
ready ends the run: there is never a fallback to another one ([Zero-config start](#zero-config-start)).
`crab acp` has no default: its host names the backend.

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
cargo build --release -p sandcrab-agent      # binaries: target/release/crab and target/release/sandcrab-agent (the same program)
```

The API key comes from the environment, a `.env` file, or the keys saved by `/login`
([Saved settings and `/login`](#saved-settings-and-login)). Without `--env-file`, crab
uses the first `.env` from the current directory up to the repository root.

```sh
echo 'ANTHROPIC_API_KEY=sk-ant-...' >> .env
# Optional: the ssh target printed in port-forward hints
echo 'SANDCRAB_AGENT_SSH_HOST=user@your-dev-host' >> .env
```

**Never commit `.env`.** It is in `.gitignore`. Debug output redacts its values. The
key never enters the sandbox: crab calls the API from the host. `ANTHROPIC_BASE_URL`
in the environment or `.env` overrides the API endpoint.

## Zero-config start

```sh
cd ~/code/app
crab          # the same as `crab .`
```

With no mount, workspace or resume on the command line, crab mounts the current
directory read-write at `/work/<directory name>` and works there, with no other mount.
`crab <dir>` does the same for another directory (like a first `--rw <dir>`, and it can
be combined with other mount flags).

The backend is the platform's default unless `--backend` or a saved default says otherwise,
and the first line says which and why:

```text
crab: backend docker (the default on this platform; --backend or `crab config set backend` changes it)
```

Before the session starts the backend is checked: the microVM backends verify their helper,
libraries and `crabd` as they are built, and Docker must answer. A backend that is not ready
ends the run with exit code 1 and the reason, for example:

```text
error: backend libkrun (saved default; `crab config unset backend` drops it) is not ready: ...
crab never falls back to another backend: fix it (`sandcrab doctor --backend libkrun` lists what it needs) or choose another with --backend <docker, firecracker, libkrun>
```

Provider, model and key come from the saved settings when no flag or variable sets them
([Precedence](#precedence)). On a terminal, with no key anywhere, crab offers
`/login` before the session starts; without a terminal (`-p`, a pipe) the error says to save
a key with `/login` or to set the variable.

## Saved settings and `/login`

The command line keeps two files under the state root (`$SANDCRAB_HOME`, else `~/.sandcrab`):

| File | Holds | Written by |
| --- | --- | --- |
| `agent/settings.json` | default backend, default provider, default model of each provider, default host-owned features (`host_owned`) | `crab config set`, `/login` (the provider), `/model` |
| `agent/credentials.json` | saved API keys, by provider | `/login`, `/logout` |

Both are written whole (a temporary file, then a rename) with mode 0600 in a 0700
directory. A `credentials.json` that another user can read is refused, like an `ssh` key:
the run goes on without saved settings and says `chmod 600 <file>`. Keys are never printed.
An OS keychain is a later step.

REPL commands:

- `/login [provider]` lists `anthropic`, `openai`, `opencode-go` (shown as "OpenCode Go"), `openrouter`,
  `subq` and `chatgpt` (marking those with a saved key or sign-in), takes a pasted key without echoing it, and
  checks it with one request that spends no tokens: the model list (`GET /v1/models` on Anthropic,
  `GET <base>/models` on OpenAI), OpenRouter's `GET <base>/key`, SubQ's `GET <base>/files?limit=1`, or Go's
  usage meters (`GET /inference/go/v1/usage`: Go's model list is public, so it cannot check a key).
  OpenRouter and SubQ serve public model lists. Only a key the provider accepted is saved; a refused key, or one
  that could not be checked (network, server error), is not. `chatgpt` takes no key: it signs in in the browser
  ([Provider `chatgpt`](#provider-chatgpt-your-chatgpt-plan)). The provider becomes the saved
  default. For the provider of the running session, the session uses the new key from the
  next request on; another provider is used from the next start, since a conversation cannot
  move between providers.
- `/model [text]` lists the provider's models (those containing `text`), numbered, and takes
  a number or an id from the list. The session uses it from the next request on, and it is
  saved as that provider's default model. `/model <exact id>` takes it at once. The list is live:
  the provider's own, or for `opencode-go` Go's list with context and prices, and for `chatgpt` the models of
  your plan.
- `/usage` prints the usage meters of the OpenCode Go plan ([Provider `opencode-go`](#provider-opencode-go)).
  Other providers answer "not available".
- `/logout [provider]` removes a saved key (and the default provider, when it was that one). For `chatgpt` it
  revokes the sign-in and deletes it. A running session keeps the key it holds until it ends.

The same three exist as commands, before any session: `crab login [provider] [--no-browser]`,
`crab logout [provider]` and `crab usage`.

`crab config` prints the saved defaults and the providers with a saved key;
`crab config set backend|provider|host-owned <value>` and
`crab config unset backend|provider|host-owned` change them (`host-owned` takes
comma-separated names: [Host-owned features](#host-owned-features)). Models are saved by
`/model`, keys by `/login`. A saved `host_owned` that is not valid (`isolation`, an unknown
name) stops the CLI at start and `crab config`, with an error naming the file (`crab acp` and
`crab serve` never read it);
`config unset host-owned` and `config set host-owned` still work, and repair it.

Keys are pasted, except for `chatgpt`, which is a sign-in: its tokens live in their own file,
`agent/chatgpt.json` (see below), not in `credentials.json`. `openai-compatible` has no address of its own and
is not in the list. The Codex CLI's stored sign-in is not read: reusing it is not allowed by OpenAI's terms, and
provider `codex` was removed ([below](#provider-codex-removed)).

`crab acp` does not read these files: it takes everything from its host's environment.

## Model providers

crab speaks three wire APIs, each through its own small client behind one boundary
(`LlmClient`); no provider framework is involved. The engine and its history are the same
on all of them.

| `--provider` | Wire API | Base URL | Key variable | Default model |
| --- | --- | --- | --- | --- |
| `anthropic` | Anthropic Messages | `https://api.anthropic.com` | `ANTHROPIC_API_KEY` | `claude-sonnet-5-5` |
| `openai-compatible` | OpenAI Chat Completions, or Responses with `--wire-api responses` | none: `--base-url` is required | `OPENAI_API_KEY`, optional (a local server may need none) | none: `--model` is required |
| `opencode-go` (alias `opencode`) | OpenAI Chat Completions (preset) | `https://opencode.ai/inference/go/openai/v1` | `OPENCODE_API_KEY`, from a workspace subscribed to OpenCode Go | `kimi-k3.1-pro` |
| `openrouter` | OpenAI Chat Completions (preset) | `https://openrouter.ai/api/v1` | `OPENROUTER_API_KEY` | none: `--model` is required |
| `subq` | OpenAI Chat Completions (preset) | `https://api.subq.ai/v1` | `SUBQ_API_KEY` | none: `--model` is required |
| `openai` | OpenAI Responses | `https://api.openai.com/v1` | `OPENAI_API_KEY` | none: `--model` is required |
| `chatgpt` | OpenAI Responses (the public API, with restricted requests) | `https://api.openai.com/v1`, fixed | none: crab's own Sign in with ChatGPT, `crab login chatgpt` (not in `crab serve`) | none: picked from the plan's model list |

```sh
# OpenRouter: one key, many vendors' models (both models checked live with the gateway probe)
OPENROUTER_API_KEY=... crab --provider openrouter --model openai/gpt-5.4-nano -w demo --backend docker
OPENROUTER_API_KEY=... crab --provider openrouter --model anthropic/claude-haiku-5.5 -w demo --backend docker

# The OpenAI API (Responses; not verified live)
OPENAI_API_KEY=... crab --provider openai --model gpt-5.4-mini -w demo --backend docker

# Any OpenAI-compatible server
crab --provider openai-compatible --base-url http://127.0.0.1:11434/v1 --model <id> \
  -w demo --backend docker
crab --provider openai-compatible --base-url https://llm.example/v1 --api-key-env MY_LLM_KEY \
  --model <id> -w demo --backend docker

# Any server that speaks the Responses API
crab --provider openai-compatible --wire-api responses --base-url https://llm.example/v1 \
  --model <id> -w demo --backend docker
```

For SubQ, run `crab --provider subq --model subq-savant-1.4` with
`SUBQ_API_KEY` set, or save a key with `/login subq`. The SubQ catalog can show
both Savant and Snap models. Choose a Savant model for Chat Completions.

For OpenAI-compatible providers the base URL ends with the version segment (`.../v1`);
crab appends `/chat/completions`, or `/responses` on the Responses API. `openai` used
to be accepted as another spelling of `openai-compatible`; it is now the OpenAI API itself.

### Provider `opencode-go`

[OpenCode Go](https://opencode.ai/docs/go) is a subscription plan: one key for a set of open and partner coding
models, with usage limits instead of per-token billing. crab speaks Chat Completions to it, the wire the preset
always used (the same base also serves Responses, Anthropic Messages and Gemini; crab does not pick the wire
per model).

```sh
OPENCODE_API_KEY=... crab --backend docker        # kimi-k3.1-pro, no --model needed
crab login opencode-go                            # or save the key once; the key is checked, not echoed
crab usage                                        # the plan's meters
```

- **Key.** `OPENCODE_API_KEY` (`oc_sk_...`), from a workspace that has a Go subscription. The variable alone
  selects the provider, and the start-up line says so. A key from a workspace without Go is refused with `403
  EntitlementError`, and crab says that this key's workspace has no OpenCode Go subscription.
- **Default model** `kimi-k3.1-pro`. `/model` lists the models of `GET https://opencode.ai/inference/go/v1/models`
  (scoped to the key) with context window and prices, read when first asked and kept for the process. When the
  list cannot be read, a built-in list takes its place, with one line saying so. Prices and ids change often on
  Go: the live list wins over the built-in one.
- **`/usage` and `crab usage`** print the plan's three meters, rolling (5 h), weekly and monthly, each with the
  percent used and its reset time (`GET /inference/go/v1/usage`). No other provider has meters: they answer "not
  available".
- **`x-opencode-session`.** Go requires this header, and crab sends it on every request: one id per session,
  kept through `/login` and `/model`, new for the next session. The user agent is `crab/<version>`.
- **Terms.** Go is documented for OpenCode and other coding agents that send typical coding-agent traffic,
  which is what crab sends.
- **`opencode` is an alias.** `--provider opencode`, `SANDCRAB_AGENT_PROVIDER=opencode`, a saved default, a
  saved key and a stored session journal under the old name are read as `opencode-go`, with one line on
  stderr; the files are rewritten under the new name on the next save. The old `opencode` preset was the
  OpenCode Console, pay as you go. It is no longer a preset: use
  `--provider openai-compatible --base-url https://opencode.ai/inference/openai/v1`.
- **Context window.** The session's window is the model's `limit.context` from the same list (live, else
  built in), not the 128k family figure for `kimi*` or `deepseek*`, so compaction starts at 40% of about 1M
  tokens. `--context-window` still wins. See [Context window and compaction](#context-window-and-compaction).
- Checked against recordings of the live model list (2026-12-17) and fake servers on loopback. **Live run
  2026-12-17** (macOS Apple Silicon, libkrun, a Go subscription): `/login opencode-go` checked and saved the
  key; a task on the default `kimi-k3.1-pro` used `file_write` and `file_read` through to a text answer;
  `/model` showed the live list with context windows and prices; `/usage` and `crab usage` printed the meters;
  `--provider opencode` gave the alias notice and `--continue` resumed the session on `opencode-go`. Prompt
  cache reads work on Go (cached tokens in the usage). Not yet run on Go: Zed over ACP and the Docker
  backend.

### Precedence

Each setting is settled on its own, in this order:

| Setting | 1. Flag | 2. Variable | 3. Saved (command line only) | 4. Otherwise |
| --- | --- | --- | --- | --- |
| Provider | `--provider` | `SANDCRAB_AGENT_PROVIDER`, else the one of `ANTHROPIC_API_KEY`, `OPENCODE_API_KEY`, `OPENROUTER_API_KEY`, `SUBQ_API_KEY` that is set. More than one set: an error that asks for `--provider`. `openai` and `chatgpt` are never chosen this way: `OPENAI_API_KEY` is set on many machines for other tools, and a sign-in is a deliberate choice | The saved default provider, else the provider of the only saved key (more than one saved and no default: an error that asks for `--provider`) | An error |
| Wire API | `--wire-api chat\|responses` | `SANDCRAB_AGENT_WIRE_API` | | The provider's. Only `openai-compatible` has a choice; naming another API for any other provider is an error |
| Base URL | `--base-url` | `SANDCRAB_AGENT_BASE_URL` (then `ANTHROPIC_BASE_URL`, for `anthropic` only) | | The provider's |
| Key | `--api-key-env <VAR>` names the variable | `SANDCRAB_AGENT_API_KEY_ENV` names it; else the provider's own variable | The key `/login` saved for the provider; never when a key variable is named | An error (`openai-compatible`: no key) |
| Model | `--model` | `SANDCRAB_AGENT_MODEL` | The provider's model saved by `/model` | `claude-sonnet-5-5` for `anthropic`, `kimi-k3.1-pro` for `opencode-go`; required for every other provider (`chatgpt`: on a terminal the start offers the plan's list, otherwise an error) |

Variables are read from the process environment, then from the `.env` file; an empty value
counts as unset. A base URL without a provider is an error: the URL does not say which API
it speaks. There is never a silent switch: when the provider follows from a key (other than
plain Anthropic, the behaviour before providers existed) or is not `anthropic`, the session
starts with a line on stderr such as

```text
crab: provider openrouter (chosen because only $OPENROUTER_API_KEY is set): https://openrouter.ai/api/v1, model openai/gpt-5.4-nano, key from $OPENROUTER_API_KEY
```

The key itself is never printed: it is held in a type whose `Debug` output is
`<redacted>`, sent only in the `Authorization: Bearer` header, and replaced by `<redacted>`
in any error text a server echoes it into. It does not appear in session journals or events.

**A `.env` file cannot send an exported or saved key somewhere else.** The file is found by walking
up from the current directory, so it can be a file someone else wrote (a cloned
repository). When the key's value comes from the process environment, the base URL
(`SANDCRAB_AGENT_BASE_URL`, `ANTHROPIC_BASE_URL`) and the name of the key variable
(`SANDCRAB_AGENT_API_KEY_ENV`) must come from a flag, the environment or the provider's default:
a `.env` that sets one of them ends the run with `a .env file may not decide where an
exported key is sent`, before any request. The same holds for a key saved by `/login`
(`a .env file may not decide where a saved key is sent`). A file that holds the key itself
may say where it goes. Whenever the base URL is not the provider's own, the start-up line above is
printed, also for `anthropic`.

A base URL with user info (`https://user:password@host/`) is refused, and the message does
not repeat it.

**Redirects and proxies.** No model client follows a redirect: a 3xx answer is an error. (A
followed redirect would carry the conversation, and for Anthropic the `x-api-key` header, to
whatever host the answer names.) The model clients use the proxy named in the environment:
`HTTPS_PROXY`, `HTTP_PROXY`, `ALL_PROXY` and their lower-case forms, with `NO_PROXY`
honoured, `http://` proxies only (no SOCKS; on macOS the system proxy settings are not
read). A host that lets this process out only through a proxy sets those variables. The MCP
client never uses a proxy ([MCP servers](#mcp-servers)).

A session records its provider and base URL (never the key) next to its model. A resume
(`--resume`, `--continue`) must run on the same provider: a history written through one
wire API is not valid on another, so a different provider is refused with the flag to use,
and a different base URL is a warning. Sessions stored before this was recorded count as
`anthropic`.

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
| `delta.reasoning_details[]` pieces | Merged by `index` and `type` into the block's `reasoning_details` (text grows, a signature is kept), stored opaque |
| `finish_reason` `stop` / `tool_calls` / `length` / `content_filter` | `end_turn` / `tool_use` / `max_tokens` / `refusal` |
| `usage.prompt_tokens`, `completion_tokens`, `prompt_tokens_details.cached_tokens` and `cache_write_tokens` (also `prompt_cache_hit_tokens`) | Uncached input, output, cache-read and cache-write tokens |
| `usage.cost` (US dollars) | The cost shown, in place of the price table |
| `--effort` | `reasoning_effort` (`xhigh` and `max` become `high`) |
| `--max-tokens` | `max_tokens`, only when given |

### What degrades on the OpenAI-compatible path

- **Prompt-cache control.** By default no `cache_control` breakpoints are sent, so caching
  is whatever the server does on its own (an OpenAI-family model on OpenRouter cached a
  repeated prefix by itself). `--cache-control` (`SANDCRAB_AGENT_CACHE_CONTROL=1`) sends the same
  two breakpoints as the Anthropic client (system prompt, end of the history) as content
  parts. It is **on by default for `openrouter` with an `anthropic/` model**, where the
  server accepts them (seen live: 12614 tokens written, then read); `--cache-control=false`
  turns it off. A server that rejects them answers with an error that names the field.
- **Thinking round-trip.** Reasoning is shown and stored, without Anthropic signatures. It
  is not sent back by default, because servers disagree on whether they want it.
  `--echo-reasoning` (`SANDCRAB_AGENT_ECHO_REASONING=1`) sends it back: the stored
  `reasoning_details` unchanged and in order when the server sent them, else the text in the
  field it arrived in. It is **on by default for `openrouter`**, whose documentation asks for
  reasoning to be passed back unmodified for tool-calling continuity;
  `--echo-reasoning=false` turns it off. The engine still strips thinking blocks after it
  edits an earlier message (image elision), as on Anthropic.
- **No adaptive thinking configuration, no beta headers, no server-side refusal fallback**
  (`--no-fallback` has no effect). A `content_filter` finish is reported as a refusal.
- **Tool calls start when the message is finished,** not block by block: this API does not
  mark the end of one call.
- **Tool-result images** arrive as a separate user message; a model without vision rejects
  them, and the engine then retries once without images, as it does on Anthropic.
- **Cost.** When the server reports what a response cost (`usage.cost`, as OpenRouter does),
  that is what the summary and `/cost` show. Otherwise the estimate uses Anthropic list
  prices by model id, and models without a known price show tokens only.
- A session history is not portable between providers; a resume on another one is refused.

### Errors

| Answer | Reported as | Retried |
| --- | --- | --- |
| 401 / 403 | `authentication_error` / `permission_error`, naming the variable the key came from | no |
| 402, or a credit, quota, billing or budget message on 400 / 403 / 429 | `insufficient_credits`: add credits or raise the budget | no |
| 404 or 400 about the model (OpenRouter: HTTP 400, `... is not a valid model ID`) | `model_not_available`, naming the model and the base URL | no |
| Other 404 | `not_found_error`: check `--base-url` | no |
| 429 | `rate_limit_error`; `Retry-After` is honoured | yes |
| 400 / 422 | `invalid_request_error`; when the server names a field crab sent (`reasoning_effort`, `cache_control`, `reasoning_details`, `max_tokens`, ...), the message names it and the flag that drops it | no |
| 408, 409, 5xx, a cut stream, an in-stream overload | as on Anthropic | yes, with backoff |

### What the Responses path translates

`--provider openai`, `--provider chatgpt` and `--wire-api responses`. Requests are stateless
(`store: false`): the whole history is sent each time, as on the other paths.

| Engine (Anthropic shape) | Responses API |
| --- | --- |
| System prompt | `instructions`. On `chatgpt` a `system` role item would be refused, so any other system message goes as `developer` |
| Tool `{name, description, input_schema}` | `{type: "function", name, description, parameters}`, with `tool_choice: "auto"` and `parallel_tool_calls: true` |
| User text, `image` block | `message` item, `role: "user"`, parts `input_text`, `input_image` (`data:` URL) |
| `tool_result` block | `function_call_output` item with `call_id`; `output` is the text, or an array of `input_text` / `input_image` parts when the result holds images |
| Assistant `text` blocks | `message` item, `role: "assistant"`, `output_text` parts |
| Assistant `tool_use` block | `function_call` item: `call_id`, `name`, `arguments` as a JSON string |
| Assistant `thinking` block that holds a stored reasoning item | That `reasoning` item as it arrived, without `id` and `status`. Only with `encrypted_content`, only when echo is on, and not when nothing follows it in the turn |
| `response.created` | Response id and model |
| `response.output_item.added` (`reasoning`, `message`, `function_call`) | `thinking`, `text`, `tool_use` block, one per `output_index` |
| `response.output_text.delta`, `response.refusal.delta` | Text of the `text` block |
| `response.reasoning_summary_text.delta` | Text of the `thinking` block (parts separated by a blank line) |
| `response.function_call_arguments.delta` / `.done`, `response.output_item.done` | The `tool_use` block, finished when its item is: arguments parsed then. Arguments that are not a JSON object are answered with an error and the tool is not run |
| `response.output_item.done` of a reasoning item | The whole item, stored opaque in the `thinking` block under `responses_item` |
| `response.completed` | `tool_use` when a function was called, else `end_turn`; `refusal` after a refusal part |
| `response.incomplete`, reason `max_output_tokens` / `content_filter` | `max_tokens` / `refusal` |
| `response.failed`, `error` | An in-stream error: rate limit, overload and server errors are retried |
| `usage.input_tokens`, `output_tokens`, `input_tokens_details.cached_tokens` and `cache_write_tokens` | Uncached input (input minus cached), output, cache-read and cache-write tokens |
| `--effort` | `reasoning.effort`, unchanged |
| `--max-tokens` | `max_output_tokens`, only when given (the ChatGPT plan endpoint accepts it; that it enforces it was not checked) |
| Always | `store: false`, `stream: true`; `reasoning.summary: "auto"` unless `SANDCRAB_AGENT_REASONING_SUMMARY=0`; `include: ["reasoning.encrypted_content"]` unless `--echo-reasoning=false`; `prompt_cache_key` (one id per session) on `openai` and `chatgpt` |

What differs from the Chat Completions path:

- **Reasoning round-trips by default.** The encrypted reasoning items are stored in the
  history and sent back, so the model keeps its reasoning between the tool calls of a task.
  `--echo-reasoning=false` (`SANDCRAB_AGENT_ECHO_REASONING=0`) asks for none and sends none.
- **Tool calls start as each one finishes,** as on Anthropic.
- **Tool-result images stay in the tool result.**
- **No cache breakpoints** (`--cache-control` has no effect): caching is automatic, helped
  by `prompt_cache_key`.
- No adaptive thinking configuration, no beta headers, no server-side refusal fallback, and
  cost is shown only for models with a known price, as on the Chat Completions path.
- The 400 / 422 advice names this path's fields (`reasoning.effort`, `reasoning.summary`,
  `encrypted_content`, `max_output_tokens`, `prompt_cache_key`, `input_image`).

**Nothing on this path is verified live with an API key.** (The same client runs provider `chatgpt`, which
was run live on the ChatGPT plan endpoint, see [Provider `chatgpt`](#provider-chatgpt-your-chatgpt-plan).)
It is built from OpenAI's documentation (read 2026-12-03) and tested on hand-written fixtures in
`tests/fixtures/openai-responses/synthetic/`, replayed through the client over a loopback
HTTP server: a tool-calling turn, parallel calls, reasoning items echoed on the next
request, usage, error mapping. The design note
[`docs/design/agent-providers.md`](design/agent-providers.md#what-a-live-check-must-cover)
lists what a live check must cover; the probe sends the same request shapes:

```sh
OPENAI_API_KEY=... crates/sandcrab-agent/scripts/responses-probe.sh openai <cheap model>
```

### Provider `chatgpt`: your ChatGPT plan

`--provider chatgpt` runs the agent on your ChatGPT plan (Plus, Pro, ...) instead of an API key, through
OpenAI's **Sign in with ChatGPT** (SIWC), a preview feature that lets a third-party agent register itself and
use the plan. crab has its own sign-in; it never reads the Codex CLI's files.

```sh
crab login chatgpt                  # opens the browser; then `crab --provider chatgpt` (or just `crab`, it is the saved default)
crab login chatgpt --no-browser     # only print the address (see "Over SSH" below)
crab logout chatgpt                 # revoke the sign-in and delete it
```

In a session, `/login chatgpt` and `/logout chatgpt` do the same. `chatgpt` is never chosen from the
environment: name it with `--provider`, `SANDCRAB_AGENT_PROVIDER`, or let the sign-in make it the saved
default. On a terminal, `crab --provider chatgpt` with no sign-in offers to sign in first.

**The sign-in.** The browser opens OpenAI's authorize page. That request is also crab's registration: it
carries `client_id=dynamic_agent_client` and `agent_name_hint=crab`, and OpenAI answers with a client id of its
own for this install. It uses PKCE. The answer comes back to a one-time listener that crab opens on
`127.0.0.1` (an ephemeral port, path `/auth/callback`): it takes one callback with the right `state`, then
closes, and gives up after 5 minutes. The address is always printed as well, in case the browser does not open.
The tokens are asked for the `chatgpt.tokens.use.direct` scope, which is what lets them use the plan.

**What is stored, and where.** `<state root>/agent/chatgpt.json`, mode 0600 in a 0700 directory, written by a
temporary file and a rename: the issuer, the client id, the access token, the refresh token, the ID token, the
expiry and scope, and the sign-in times. Beside it are `chatgpt-host-id` (a random id of this install, kept
across sign-outs so that a new sign-in is the same install to OpenAI) and `chatgpt.lock`. A `chatgpt.json` that
another user can read is refused with the `chmod 600` to run. No token is printed, logged, put in an error, an
event or a session journal; errors name the file, the HTTP status and the OAuth error code only.

**Refresh.** An access token lasts 1 hour, a refresh token 30 days, and the refresh token is replaced at every
refresh. crab refreshes when the access token is within 5 minutes of its expiry, and once after a 401, then
sends the request again. The file is re-read under the lock first, so crab processes that share a state root
spend the rotating refresh token once. A refresh that OpenAI refuses says to run `crab login chatgpt` again.

**Sign-out.** `/logout chatgpt` and `crab logout chatgpt` revoke the refresh token at the issuer's revocation
endpoint and delete the file. The file is deleted even when the revocation fails; the message says so, and the
access then expires by itself or can be removed in your ChatGPT settings.

**What it calls.** The public Responses API, `https://api.openai.com/v1/responses`, with the access token. The
base URL is fixed: the tokens are issued for that API only, so `--base-url` (or its variable) with another
address is an error, and so is `--api-key-env`. The endpoint takes fewer request fields than the API with a key:
crab always sends `stream: true` and `store: false`, never `temperature`, `metadata`, `truncation`, `user`,
`previous_response_id`, `background`, `conversation`, `max_tool_calls`, `prompt_cache_retention`,
`safety_identifier`, `top_logprobs` or `top_p`, and puts the system prompt in `instructions`. It sends an
`originator: crab` header and a `prompt_cache_key` per session. The model is picked from the plan's list
(`GET /v1/models`, the models the plan shows): there is no default, and on a terminal the start asks. A plan
usage limit is not retried; it is reported with its reset time when OpenAI gives one.

**Where it is not available.**

- **`crab serve`: refused, signed in or not.** The SIWC terms (section 3.1) say not to provide general-purpose
  API access for other tools, and `serve` hands other programs an API on your plan.
- **`crab acp --host-sandbox`: refused.** Its tools run as the agent's own user and could read
  `chatgpt.json`.
- **`crab acp`** (one session per user, for that user) and the command line use it. ACP never starts a browser:
  it uses the sign-in saved by the same user on the same state root, and otherwise says to run
  `crab login chatgpt`.

**Sign in on a machine you do not share.** While the browser opens, the sign-in address is on the command
line of the opener (`open` or `xdg-open`), so on a multi-user host another local user can see it in the
process list. Sign in on your own machine, and check the "signed in as <email>" line printed after the
sign-in: it names the account the tokens are for.

**Over SSH, and on machines with no browser.** There is no device-code flow: the OAuth discovery document of
OpenAI advertises none. The browser must reach the 127.0.0.1 of the machine that runs `crab login`, so sign in
on a machine that has a browser. OpenAI's documentation for remote machines is to copy the credential file; the
refresh token rotates, so a copy used on two machines at once will invalidate one of them. Prefer one sign-in
per machine.

**Status.** SIWC is a preview: its endpoints, refused fields and plan limits may change, and registration may
be closed. The route was checked live on 2026-12-17 on a ChatGPT Plus plan with a probe script (the findings
are in [agent-providers.md](design/agent-providers.md#live-check-2026-12-17)); the client is tested against a
fake issuer and a fake Responses server. `crab` itself was then run live on 2026-12-17 (macOS Apple Silicon,
libkrun, ChatGPT Plus, model `gpt-6-luna`): `crab login chatgpt` in the browser, a one-shot task that used
`file_write` and `file_read`, `--continue` on that session, and `crab logout chatgpt` (token revoked, file
deleted) all worked ([the run](design/agent-providers.md#live-run-of-crab-2026-12-17)).

**A session that ran on `codex`** resumes on `chatgpt`, with one notice and without its stored reasoning items
(they were encrypted for the other endpoint). Sign in first with `crab login chatgpt`.

### Provider `codex` (removed)

`--provider codex` reused the ChatGPT sign-in that the official `codex login` stored in
`$CODEX_HOME/auth.json`, and called the ChatGPT-backed Codex endpoint with it. **On our reading of OpenAI's
published terms (2026-12-03) that is prohibited**, and the account holder risks rate limits, suspension or loss
of the ChatGPT account. The quotes and the reasoning are in
[agent-providers.md](design/agent-providers.md#c-what-openais-terms-say-about-reusing-that-sign-in). It was
first refused without `--allow-codex-token-reuse`, and is now gone, with the flag and the code that read and
refreshed the Codex file. `--provider codex` (flag, `SANDCRAB_AGENT_PROVIDER` or a saved default) is an
error that names `--provider chatgpt`, the route OpenAI does offer.

### What is verified

The Chat Completions client was checked against OpenRouter on 2026-12-03 with the probe script, on
`openai/gpt-5.4-nano`, `anthropic/claude-haiku-5.5` and `deepseek/deepseek-v4.1-flash`. The
responses are kept, sanitized, in `tests/fixtures/openai-compatible/openrouter/`, and the
tests replay them through the client over a loopback HTTP server. Two hand-written fixtures
remain in `tests/fixtures/openai-compatible/synthetic/` for what no recording covers
(interleaved argument pieces, `reasoning_content`). OpenCode Go is built from its
documentation and a recording of its live model list.

| | OpenRouter | OpenCode Go |
| --- | --- | --- |
| Base URL, `Authorization: Bearer` | verified live | from the docs (read 2026-12-16); its model list (`/inference/go/v1/models`, no key) was read live on 2026-12-17 |
| Streamed tool call: argument pieces assemble to valid JSON, `finish_reason` `tool_calls` / `stop` / `length`, `[DONE]` | verified live, three models | not verified |
| Follow-up request with the `tool` result, through to a text answer | verified live with the probe's request, which has the same shape as the client's; replayed through the client | not verified |
| Two parallel tool calls in one message | verified live, three models | not verified |
| Usage in the stream: `prompt_tokens`, `completion_tokens`, `cached_tokens`, `cache_write_tokens`, `cost` | verified live | not verified |
| Automatic caching (OpenAI family): 6912 of 7021 prompt tokens read on the repeat | verified live | not verified |
| `cache_control` parts on the system prompt (Claude): 12614 tokens written, then read | verified live | not verified |
| `cache_control` on the last `tool` / `user` message (the second breakpoint) | not verified | not verified |
| Reasoning arrives as `delta.reasoning` with `delta.reasoning_details` (Claude, DeepSeek) | verified live | not verified (field name unknown) |
| Two-step tool loop with `reasoning_details` echoed back | not verified live: built from OpenRouter's documentation, tested on replayed recordings | not verified |
| Unknown model: HTTP 400, `{"error":{"message":"... is not a valid model ID","code":400}}` | verified live | not verified |
| Wrong key | the probe's fake key was answered 401 `Missing Authentication header`; a well-formed wrong key is not verified | not verified |
| Rate-limit and no-credit answers | not verified: mapped from the documented shapes | not verified |
| `x-opencode-session` header (sent by the `opencode-go` preset only, one id per session; Go requires it) | not sent | from the docs; the id format is a guess |
| A real `crab` run end to end on this path | not verified | not verified |

To verify more, or another server, run the probe with a key in the environment. It sends
the same request shapes, prints a summary and writes sanitized responses:

```sh
OPENROUTER_API_KEY=... crates/sandcrab-agent/scripts/gateway-probe.sh openrouter <cheap model>
PROBE_API_KEY=...      crates/sandcrab-agent/scripts/gateway-probe.sh https://llm.example/v1 <cheap model>
```

## Usage

```sh
# Interactive REPL on a persistent workspace
crab -w myproj --backend docker

# One-shot task (exit 0 = done, 1 = not done, 130 = Ctrl-C)
crab -w myproj --backend docker -p "add a footer with a GitHub link"
echo "run the tests and fix failures" | crab -w myproj --backend docker -p -

# The live-check run: Vite site, read-only kit from the repo, a published dev port
crab --workspace landing --template ts-dev \
  --mount-host docs/site:/kit:ro --network unrestricted --port 5173 \
  --backend docker

# Hardware-isolated microVM on a Mac (or Linux): work on a host directory, live over virtio-fs
crab --template base --mount-host ~/code/myrepo:/workspace:rw --network disabled \
  --backend libkrun

# Several host directories: read-write ones to work in, read-only ones to read from.
# They land at /work/app, /work/lib and /work/design-system; /work/app is the working directory.
crab --backend libkrun --rw ~/code/app --rw ~/code/lib --ro ~/code/design-system

# Pick up the last session of these mounts in a new sandbox (see "Sessions and resume")
crab --backend libkrun --rw ~/code/app --rw ~/code/lib --ro ~/code/design-system --continue
```

`SANDCRAB_BACKEND=<backend>` can replace the flag.

### REPL vs `-p`

| | REPL (no `-p`) | One-shot (`-p <task>` or `-p -` for stdin) |
| --- | --- | --- |
| Sandbox | Lives until `/exit` or Ctrl-D (no TTL: an idle session keeps it) | Destroyed when the task ends, unless `--keep-alive` |
| Published ports | Reachable for the whole session | Reachable only while the task runs (the banner says so, and the model is told not to present the URL as live) |
| Exit code | 0 | 0 done, 1 not done (a limit of the prompt, a loop, refusal, API error, full context, lost sandbox), 130 Ctrl-C |

REPL commands: `/exit` (or Ctrl-D) quits, destroys the sandbox and keeps the workspace;
`/reset` forgets the conversation and keeps the sandbox; `/compact` reduces the size of the conversation (see [Context window and compaction](#context-window-and-compaction));
`/ports` lists published ports; `/cost` shows token usage, estimated cost and how full the
context window is; `/login`, `/logout` and `/model` save a key, remove one and pick the model
([Saved settings and `/login`](#saved-settings-and-login)); `/help`. Ctrl-C interrupts the current turn
(model call or running tools). At the prompt, Ctrl-C clears a typed line; at an empty prompt a second Ctrl-C in a row
quits, as does Ctrl-D. REPL history is saved at `<state root>/crabagent_history`.
Quitting does not lose the conversation: `--continue` or `--resume <id>` picks it up again.

### `--keep-alive SECS`

Only with `-p`. After the task finishes, the sandbox and its published ports stay up for
`SECS` seconds so a preview URL is reachable. Ctrl-C ends the hold early. The model is
told the sandbox stays up and to leave its server running. Default `0` (destroy at once).
The hold is skipped when the run was interrupted or the sandbox was lost.

```sh
crab -w landing --port 5173 --network unrestricted --backend docker \
  -p "start the dev server on 5173" --keep-alive 600
```

## Flags

| Flag | Default | |
| --- | --- | --- |
| `[DIR]` (positional) | the current directory, when no mount, workspace or resume is given | A host directory mounted read-write as the working directory, like a first `--rw` (`<dir>[:<path>]`). See [Zero-config start](#zero-config-start) |
| `-w, --workspace <name>` | none | Persistent workspace, created if missing, mounted read-write at `--cwd` (default `/workspace`) |
| `-t, --template <name>` | `ts-dev`; on a resume, the session's | Sandbox template |
| `-m, --mount <ws>:<path>[:rw\|ro]` | none | Mount an existing workspace (default `rw`). Repeatable |
| `--mount-host <dir>:<path>[:ro\|rw]` | `ro` | Register a host directory as a workspace and mount it. Repeatable |
| `--rw <dir>[:<path>]` | guest path `/work/<dir name>` | Mount a host directory read-write. Repeatable |
| `--ro <dir>[:<path>]` | guest path `/work/<dir name>` | Mount a host directory read-only. Repeatable |
| `--cwd <path>` | `/workspace` with `-w`, else the first rw mount, else the first mount, else the template workdir | Working directory in the sandbox |
| `--network disabled\|unrestricted` | template's (`disabled` for all five) | Network policy |
| `--port <n>` | none | Publish a guest port on host `127.0.0.1:<random>`. Repeatable |
| `-e, --env KEY=VALUE` | none | Sandbox environment variable. Repeatable |
| `--backend docker\|libkrun\|firecracker` | the saved default, else libkrun on Apple Silicon macOS, Docker elsewhere | Only backends compiled into the build parse. Also `SANDCRAB_BACKEND`. Printed at start; one that is not ready ends the run, never a fallback |
| `--allow-insecure` | off | **Deprecated no-op**, hidden from `--help`: prints a warning, no other effect. Same for `SANDCRAB_ALLOW_INSECURE` |
| `--state-dir <dir>` | `$SANDCRAB_HOME`, else `~/.sandcrab` | State root |
| `--templates-dir <dir>` | `./templates`, then `<state root>/templates` | Repeatable, first wins |
| `--crabd <path>` | `$SANDCRAB_CRABD`, else the `crabd` next to the `crab` binary (links resolved, so an installed release finds its own), else `<target dir>/<arch>-unknown-linux-musl/release/crabd` (target dir: `$CARGO_TARGET_DIR`, else `target/`) | Static `crabd` |
| `--provider anthropic\|openai-compatible\|opencode-go\|openrouter\|subq\|openai\|chatgpt` | the one of `anthropic`, `opencode-go`, `openrouter` and `subq` whose key is set, else the saved default | See [Model providers](#model-providers). `opencode` is read as `opencode-go`; `codex` is an error that names `chatgpt`. Also `SANDCRAB_AGENT_PROVIDER` |
| `--wire-api chat\|responses` | `chat` | `openai-compatible` only: the API the server is spoken to in. Also `SANDCRAB_AGENT_WIRE_API` |
| `--base-url <url>` | the provider's | Needs a provider. Also `SANDCRAB_AGENT_BASE_URL` |
| `--api-key-env <VAR>` | the provider's | Name of the variable that holds the key. Also `SANDCRAB_AGENT_API_KEY_ENV` |
| `--model <id>` | the model saved by `/model`, else `claude-sonnet-5-5` on `anthropic`; required otherwise | Also `SANDCRAB_AGENT_MODEL` |
| `--effort low\|medium\|high\|xhigh\|max` | model default | `output_config.effort`; `reasoning_effort` on Chat Completions; `reasoning.effort` on Responses. Also `SANDCRAB_AGENT_EFFORT` |
| `--max-tokens <n>` | `64000` on `anthropic`; not sent otherwise | Per model response |
| `--echo-reasoning[=true\|false]` | on for `openrouter` and on the Responses API, off otherwise | OpenAI paths: send reasoning back. Also `SANDCRAB_AGENT_ECHO_REASONING` |
| `--cache-control[=true\|false]` | on for `openrouter` with an `anthropic/` model, off otherwise | OpenAI-compatible providers: send `cache_control` breakpoints. Also `SANDCRAB_AGENT_CACHE_CONTROL` |
| `--max-turns <n>` | `100` | Model calls per user turn. Also `SANDCRAB_AGENT_MAX_TURNS` |
| `--max-retries <n>` | `20` | Retries of model requests per user turn, summed over its requests; `0`: no cap. Also `SANDCRAB_AGENT_MAX_RETRIES` |
| `--max-wall-secs <s>` | no cap | Seconds one user turn may run. Also `SANDCRAB_AGENT_MAX_WALL_SECS` |
| `--max-turn-tokens <n>` | no cap | Tokens one user turn may use (prompt tokens of every request plus output). Also `SANDCRAB_AGENT_MAX_TURN_TOKENS` |
| `--max-turn-cost <usd>` | no cap | US dollars one user turn may cost, where the cost is known. Also `SANDCRAB_AGENT_MAX_TURN_COST` |
| `--loop-limit <n>` | `8` | Stop a turn when the same tool calls returned the same results this many rounds in a row; `0`: never. Also `SANDCRAB_AGENT_LOOP_LIMIT` |
| `--context-window <tokens>` | Go's model list on `opencode-go`, else per model family, else `128000` | The model's context window. Also `SANDCRAB_AGENT_CONTEXT_WINDOW` |
| `--compact-at <percent>` | `40` | Compact when the conversation takes this share of the window after the reserve; `0`: never automatically. Also `SANDCRAB_AGENT_COMPACT_AT`. A value above `0` given here conflicts with host-owned `compaction` |
| `--host-owned <names>` | the saved default, else none | Features the embedding host provides, comma-separated (`browser,sessions`; `none` alone: none). `isolation` is refused by the CLI and ACP. Also `SANDCRAB_AGENT_HOST_OWNED`. `crab serve` parses it and ignores it. See [Host-owned features](#host-owned-features) |
| `--context-reserve <tokens>` | `20000` | Part of the window kept free for the answer. Also `SANDCRAB_AGENT_CONTEXT_RESERVE` |
| `--max-result-bytes <n>` | `98304` | The most bytes one tool result may put into the conversation. Also `SANDCRAB_AGENT_MAX_RESULT_BYTES` |
| `--no-fallback` | off | Do not send the server-side refusal fallback (`anthropic` only) |
| `--resume <id>` | none | Continue the stored session `<id>` in a new sandbox with its mounts |
| `--continue` | off | Continue the most recent session with the mounts given, or, with none given, the one started from the current directory |
| `--override-mounts` | off | With `--resume` / `--continue`: accept mounts that differ from the stored ones |
| `-p, --prompt <task>` | REPL | One task; `-` reads it from stdin |
| `--keep-alive <secs>` | `0` | Requires `-p`; see above |
| `--env-file <path>` | first `.env` from cwd up to the repo root | Where the API key and the `SANDCRAB_AGENT_*` variables are read |
| `--timings` | off | Print timing marks: start-up, sandbox spawn, and per turn the time to first token, each tool round trip and the harness overhead of every step |
| `--context-report` | off | Print the fixed prefix of an `acp --host-sandbox` session in the current directory: the system prompt cut at its headings and each tool definition, with bytes and the agent's own token estimate, then exit. Starts no sandbox and calls no model. Refuses `-p`, `--resume`, `--continue`, a subcommand, and the flags that shape a session's prefix (a `DIR`, `--rw`, `--ro`, `--cwd`, `--workspace`, `--mount`, `--mount-host`, `--template`, `--network`): the report is for the current directory only. The budget enforced in CI is counted in `o200k_base` tokens: see `docs/bench/agent-baseline.md` |
| `-v` / `-vv` | off | Debug logs to stderr |

`crab sessions` lists the stored sessions (it takes `--state-dir`). `crab config`
shows and changes the saved defaults ([Saved settings and `/login`](#saved-settings-and-login)).

## Mounts

- No mount, workspace or resume at all: the current directory is mounted read-write at
  `/work/<directory name>` and is the working directory (`crab` is `crab .`).
- `-w <name>` mounts the workspace read-write at `/workspace` (or `--cwd`).
- `--mount-host dir:/path[:ro|rw]` registers `dir` as a host-dir workspace named
  `host-<basename>` (suffix `-2`, `-3`... on name clashes) and mounts it, **read-only by
  default**. Running it again for the same canonical directory reuses the registration.
  Sandcrab never deletes a registered host directory.
- `--rw dir[:/path]` and `--ro dir[:/path]` are the short form of `--mount-host`: the mode
  comes from the flag and the guest path defaults to `/work/<directory name>`. With
  several of them, `--rw` mounts come before `--ro` mounts, each in command-line order;
  the first read-write mount of the session is the working directory unless `--cwd` (or
  `-w`) says otherwise; with no read-write mount, the first mount is. A directory that does not exist, and two host mounts that would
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

The ssh target is `SANDCRAB_AGENT_SSH_HOST` (environment or `.env`), else `$USER@<hostname>`.

## Caches

`$HOME` is the image's home (`/home/sandcrab` in the templates), not the working directory,
so caches and dotfiles do not land in your project: commands run with the image's `ENV`
(`HOME`, `XDG_*`, `PATH`, ...) and `--env` on top. On Vercel the image's `ENV` is the `env` of
its `[vercel.images]` entry, which `templates/push-vercel.sh` prints
([cloud-vercel.md](cloud-vercel.md#config)). An entry without `env` (the reference alone, or
upload mode onto the managed image unless you add `env`) leaves `HOME` in the working
directory, and `doctor` warns.

`$HOME` and everything outside the read-write mounts is reset every session. So that
`npm i`, `uv sync` or a Playwright browser download survive, crab points the package
caches into the workspace when the cwd is a read-write workspace mount:

- `XDG_CACHE_HOME=<cwd>/.cache` (pip / uv, Playwright on Linux)
- `npm_config_cache=<cwd>/.cache/npm`

The redirect applies to **Sandcrab-managed workspaces** (`-w`), not to registered host
directories (your own repos mounted with `--mount-host ... :rw`), so crab does not
write cache folders into them. `--env` overrides both variables. Templates that set an
explicit path in the image keep it (`render` and `general` set `PLAYWRIGHT_BROWSERS_PATH`). The model is
told to keep `.cache` out of git and out of build output.

Other sandbox facts the system prompt states:

- `/tmp` may be `noexec` (it is on Docker): binaries and shared libraries cannot run
  from it. Use `$HOME` or the workspace (e.g. `export TMPDIR=$HOME/.tmp`).
- Core dumps are disabled on Docker (`ulimit -c` is 0), so crashing processes do not
  leave `core.*` files in the workspace.

## Images

The model can look at images. When `download` (or a `file_read` of a binary image file)
returns a PNG, JPEG, GIF or WebP (detected by magic bytes), crab sends it to the
model as an `image` content block inside the `tool_result`, next to a short text note.
The model never receives base64 as text:

- An image is attached only if it is intact and within the API's limits (5 MiB of base64
  per image, and a maximum pixel size per side). Otherwise the model gets a text summary.
- Other text files up to 64 KiB come back as text; any other file is summarised as size,
  sha256 and MIME type.
- Only the most recent few images stay in the conversation history. Older ones are
  replaced with placeholders, which keeps requests small.
- If the API rejects an image (HTTP 400), crab removes it and retries the request
  once.

Browsers: only the **`render`** and **`general`** templates ship headless Chromium + Playwright
(`require('playwright')`, `chromium` on PATH). `ts-dev` has no browser. Use one of them
for tasks that need screenshots, or expect a Playwright download into the workspace cache
on the first run.

## Templates

| Template | Contents | Browser |
| --- | --- | --- |
| `base` | Debian 13 trixie-slim + core CLI utilities | no |
| `python-dev` | Python 3.15 + uv + ruff + pytest + mypy | no |
| `ts-dev` (default) | Node.js 26 + pnpm + bun + TypeScript + vitest + biome, plus Debian `python3` (no pip/venv) | no |
| `render` | Node + Playwright with bundled Chromium, ffmpeg, ImageMagick, Typst | **yes** |
| `general` | `ts-dev` + C toolchain, pip, uv, Playwright with bundled Chromium, agent-browser, ffmpeg, sqlite3, ssh, editors (amd64: 1 GB compressed, 2.5 GB unpacked; `ts-dev` is 291 MB and 0.8 GB) | **yes** |

## Sessions and resume

Every session is saved to a journal, `<state root>/agent/sessions/<session id>.jsonl`
(directory `0700`, files `0600`). The banner and the last line of a run print the id. This
section is the command reference; what survives a close, a restart and a resume, and the
context budget, are in [sessions.md](sessions.md).

When the host owns sessions (`--host-owned sessions`: [Host-owned
features](#host-owned-features)), no journal is written, and `--resume` and `--continue`
are refused at start.

```sh
crab sessions                                  # id, title, last activity, turns, template, directory, mounts
crab sessions list                             # the same
crab sessions title 20261202-101500-ab12cd "Fix the login form"   # set a title
crab sessions title 20261202-101500-ab12cd --clear                # remove it
crab sessions delete 20261202-101500-ab12cd    # remove the journal, its events and its summary
crab --backend libkrun --continue              # the most recent session started from this directory
crab --backend libkrun --rw ~/code/app --continue   # ... or the most recent one with these mounts
crab --backend libkrun --resume 20261202-101500-ab12cd
```

A resume replays the journal into a **new sandbox with the mounts the session was started
with**. The conversation continues where it stopped: the model receives the earlier messages
exactly as they were (thinking blocks with their signatures included), the turn counter and
the usage totals go on, and `/cost` covers the whole session. With the first prompt the
model is told that the sandbox is new: processes started earlier and everything outside the
mounts are gone, the mounted directories are as they were left.

- **What comes from the session**: mounts (`-w`, `--mount`, `--mount-host`, `--rw`, `--ro`),
  and, unless the command line gives them, `--template`, `--network`, `--cwd` and `--port`.
  The backend, the model, `--env` values and `ANTHROPIC_API_KEY` always come from the
  command line and the environment (`--env` values are not stored: they may be secrets).
- **Mounts that differ are refused.** If the command line gives mounts and they are not the
  stored ones (another directory, another guest path, `ro` instead of `rw`), the resume
  stops before anything is spawned and prints both lists. `--override-mounts` says the new
  mounts are meant; the session then keeps them.
- **A mount that is gone is an error.** A stored host directory that no longer exists, or a
  workspace that was removed, stops the resume with a message that names it.
- `--continue` with mount flags picks the most recent session with exactly those mounts;
  without them, the most recent session started from the current directory.
- One process per session: a journal that another `crab` has open is refused.
  This holds for `sessions title` and `sessions delete` too: a session in use is neither
  titled nor deleted from the command line, and nothing of it is removed.
- A title is one line of at most 200 characters; surrounding spaces are trimmed, and an
  empty title or one with control characters is refused.
- `/reset` forgets the conversation in the journal too (a later resume starts empty).

### What the journal holds

One JSON object per line, each with a wall-clock `ts` (RFC 3339, UTC):

| Record | Written | Contents |
| --- | --- | --- |
| `session` | first line | `v` (format version, 2; version 1 journals are still read), `id`, `model`, `system` (the system prompt), `spec`: `dir` (where the command was run), `template`, `backend`, `network`, `cwd`, `ports`, `mounts` (`kind` `primary` / `workspace` / `host`, `workspace` or `host`, `guest`, `read_only`) |
| `step` | during a turn: after every assistant message and after every round of tool results; after a compaction | `turn`, `step` (the model request it follows; `0` between turns), `model`, `base`, `messages`, `totals`, and for a compaction `compaction` (`reason` `auto` / `manual` / `overflow`, messages and tokens before and after) |
| `turn` | once per user turn, when it ends | `turn`, `started`, `model`, `base`, `messages` (what the steps have not written, usually none), `outcome`, `in_flight` (a cancelled turn), `usage` (this turn), `totals` (the session, per model), `timings` (the marks of `--timings`, in microseconds) |
| `reset` | `/reset` | |
| `spec` | a resume with another spec (`--override-mounts`, another template or directory) | the new `spec` |
| `title` | a title is set or cleared | `title` (absent when the title was cleared) |
| `end` | the session closes | `turns`, `totals` |

`messages` are the exact API messages. `base` says how many messages of the history before
the record stay: a plain turn appends (`base` is the previous length), a turn that changed
earlier messages (old images replaced by placeholders, an image the API rejected, a rejected
turn rolled back) has a smaller `base` and carries everything after it again. Replaying is
"keep `base` messages, then append `messages`", record by record.

The journal is written **step by step**. Every assistant message and every round of tool
results is appended as it completes, in one `write` of what changed; the file of a new
session appears with its first answer, or earlier when a title is set before it. A process that is killed or crashes in the middle of
a turn therefore loses nothing that finished: a resume has the prompt, every completed
round, and the model's last message. Tool calls of that message that have no result (the
process died while they ran) are answered on resume with an `interrupted` error that says
their effect is unknown, so the model checks before it repeats them. Nothing is run again.

Durability: a `step` record is in the file at once (which is what survives the death of the
process) and its `fdatasync` runs on another thread, at most every 250 ms, so the turn loop
never waits for a disk. The `turn` record that closes a turn is followed by `fdatasync`
before the turn is reported as finished, and so are `reset`, `spec`, `title` and `end`
records (a title change is answered only once it is on the disk). A power cut can therefore cost the last steps of a
running turn, never a finished turn. A record cut short by a crash is dropped when the
journal is loaded, and removed on the next resume. Measured cost of a step record on the
build host (debug build, 4 KiB tool result, spinning disks): 0.3 ms at the median and at
p95, so at most 0.6 ms for a step with a tool round (budget: 1 ms).

A compaction is a `step` record with `base: 0` whose `messages` are the compacted
conversation. Replaying the journal gives that conversation: a resume never asks a model
for a summary again.

Journals of format 2 are refused by older builds; this build reads format 1.

The `title` record keeps the format at version 2, but builds before it (0.4.x and earlier
2.x builds) do not know it: they refuse to resume a session that has ever been titled (as
damage in the middle of the file, or as a last record they cannot read). Clearing a title writes another `title` record, so it does
not make the journal readable for them again.

### Session summary

Beside the journal, `<session id>.meta.json` (`0600`, at most 16 KiB) holds what a listing
shows: id, creation time, last activity, turns, model, spec and title, with the length of
the journal it was written for. It is only a cache: it is replaced (written to a temporary
file, then renamed) with every record except `step`, and the journal stays authoritative.
`crab sessions` reads the summaries and only looks at the size of each journal;
it reads a journal instead when its summary is missing, damaged, too large, or was written
for a journal of another length. That is the case for a session that is running, one whose
process was killed in the middle of a turn, and one an older build wrote to; resuming such a
session writes a current summary.

### Session events

Beside the journal, a saved session keeps its events (what the REPL and an ACP client are
shown: text and thinking deltas, tool calls and results, usage, retries, notices, turn
ends) in `<session id>.events` (`0600`): one JSON object per line, flat, with `session`,
`seq` (from 1, no gaps), `at_us` (microseconds since that run's engine started), `type`
(`ready`, `text_delta`, `tool_call_finished`, `turn_finished`, `closed`, ...) and the
event's fields. Durations are microseconds, in fields named `*_us`. A tool result's
attached image is not in the file (its `output` still says what the image is); the bytes
are in the journal.

The file appears with the journal, when the model first answers or the first turn ends (the
events before it are written then, so it always starts at `seq` 1; there is never one
without the other), and a resume continues the numbering after the last stored event: a
session that ran several times is one stream, with a `closed` event at the end of each run.
Each event is one `write`; `fdatasync` follows every `turn_finished` and `closed`. A line
cut short by a crash is not read, and is removed on the next resume. Sessions saved before
this file existed have none; their next run starts one at `seq` 1. `crab sessions`
never reads this file (it reads the summaries above, or the journals).

A reader that is behind the events a running session holds in memory reads the older ones
back from this file, each line once. A read that fails with an I/O error is tried again a
few times; events it still cannot read, or that are damaged in the file, are skipped with a
warning in the log, and the reader sees the jump in `seq`.

Journals contain everything the model saw and wrote, image bytes and file contents included:
treat them as sensitive and scan before sharing. The older `--transcript` log is gone: the
journal replaces it (per-request records and response ids are no longer written; the
messages, usage and timing marks are).

## Context window and compaction

A session never runs into the end of the model's context window by surprise. The budget model
(window, output reserve, trigger, summary costs and what a summary request spends) is described
in [sessions.md](sessions.md#context-budget); this section is what the flags and the front ends
do with it.

**The window.** `--context-window` (or `SANDCRAB_AGENT_CONTEXT_WINDOW`) says how large it is.
Without it, on `opencode-go`, the window is the one Go's model list gives the model (`limit.context`: about
1M tokens for most models, 500k for `grok-4.7`): the live list, read once per process in the background when
the session's client is built (a short timeout, no key, nothing said when it fails) or by `/model`, else the
built-in list, which carries the same windows. Otherwise, and for a model neither list has, a table by model
family is used: `claude-*` 200k tokens, `gpt-5*` 272k,
`gpt-4.1*` / `o3*` / `o4*` 200k, `gpt-4*` / `deepseek*` / `kimi*` 128k (a vendor prefix such
as `anthropic/` is ignored); any other model is taken to have 128k. Only the Claude figure
is checked against a provider's documentation; set the variable where another one is wrong.
If a provider answers "context too long" below the assumed window, the session uses the
size of that request as the window from then on.

**The meter.** After every model request the provider's own count (all prompt tokens,
cached ones included, plus the answer) is the size of the conversation; what is added
afterwards (tool results, the next prompt) is estimated at 3 bytes per token until the next
count. `/cost` prints it; ACP reports it in `usage_update`.

**Result caps.** The results of one round together may take a twelfth of the room the
conversation has left in the window minus the reserve for the answer, counted at 2 bytes
per token because logs and numbers are dense, shared evenly by the round's calls. One
result never takes more than 96 KiB (`--max-result-bytes`) and is never cut below 2 KiB.
On a 200k window that is about 29 KiB at the start of a session, 13 KiB when it is half
full, about 18 KiB at the default (40%) compaction threshold and 2 KiB once the window is
full, so a late call cannot fill the window. The room is measured to the window, not to the threshold: caps
that shrink to the floor as the conversation nears the threshold slow it down so much that
it is never compacted, and every later request resends the long history (the agent bench's
50-prompt session sent 9.28M tokens that way, 7.99M with the earlier fixed caps and 7.64M
as it is now). This is applied to every tool, MCP tools included (`crabd` already bounds
`bash` at 32 KiB per stream, `file_read` at 2000 lines and `grep` at 100 matches per file;
an MCP result was bounded only at 64 KiB of text per call, and a `file_read` of very long
lines not at all). A larger result keeps its start and its end around a line that says
how many bytes were left out and how to ask that tool for less: `offset` and `limit` for
`file_read`, filtering or a file for `bash` and `process_poll`, a narrower `pattern`,
`root` or `glob` for `grep` and `glob`, a narrower `path` or smaller `depth` for
`list_dir`, a smaller piece for any other tool.

**Automatic compaction.** Before a model request, the agent compacts when the
conversation takes 40% of the window left after the answer reserve (`--context-reserve`,
20k tokens by default). In a 200k window, that is 72k tokens. Change the percentage with
`--compact-at <percent>` or `SANDCRAB_AGENT_COMPACT_AT`. Set it to `0` to disable
automatic compaction. Between triggers, new messages usually extend the cached prefix.
Image elision and recovery from a provider error can still rewrite earlier messages.

1. The harness replaces bulky old tool results with short stubs. It keeps the tool
   calls, their result IDs, and the conversation around them. If this frees enough
   room, the agent makes no summary request.
2. If stubbing falls short, the model summarises the old messages from the original
   history with the same system prompt and tools, so the summary request can reuse
   the warm cache. The harness carries the project instructions and bounded excerpts
   of the user's messages. Recent messages can use up to a quarter of the threshold
   (18k tokens with the defaults), with each tool call kept together with its result.
3. If the summary also fails to make enough room, the harness drops the oldest
   messages at boundaries that preserve tool-call and result pairs. It keeps the
   project instructions, bounded excerpts of user messages, and the active tail.

The append-only session journal keeps the original messages and tool results and
records the compacted history that resume will replay. The agent removes thinking
blocks whose preceding history changed. After a summary or drop inside a turn, the
harness adds a note asking the model to continue the unfinished work.

- `--timings` shows the time a compaction took as `compaction`, per step and per turn; it
  is not counted as harness overhead (journal: `timings.steps[].compaction_us`).
- The CLI prints one line. ACP sends `compaction_update`s when the client advertised
  `clientCapabilities.session.compaction` (below), else a `usage_update` with
  `_meta.sandcrab.compaction` and a `method` of `stubbed`, `summary`, or `dropped`.

`/compact` does the same on request, between turns. Over ACP it is a prompt: `/compact` (or
`/compact` followed by whitespace and any text, which is ignored) sent as the text of
`session/prompt` runs the compaction and no model turn, and the prompt ends `end_turn` when it is done,
`cancelled` after `session/cancel`. A conversation that is too short, or a compaction that fails, also ends
`end_turn`, with one short `agent_message_chunk` that says why; it is not a JSON-RPC error. The agent lists
the command in an `available_commands_update` after `session/new`, `session/load` and `session/resume`.
The wire contract is [host-mode.md §5.7](design/host-mode.md).

**When the provider says the conversation is too long anyway** (the window was assumed too
large, or the estimate was off): the conversation is compacted and the request is sent
again, once. That answer is recognised from the provider's error type or code where it has
one (`context_length_exceeded`), and otherwise from a short list of exact phrases. If
compacting does not help either, the turn ends with its own outcome (CLI: an error line,
exit 1; ACP: error `-32603` with `data.kind: "context_limit"`). Nothing is rolled back:
what the turn did stays in the conversation and in the journal, and the session can be
used (`/compact`, `/reset`, a smaller request).

**When the host owns compaction** (`--host-owned compaction`, or `compaction` in ACP's
`hostOwned`: [Host-owned features](#host-owned-features)), the agent never compacts: there is
no automatic compaction, `/compact` is refused with `compaction is owned by the host`, and
a "context too long" answer, or an answer the provider cut where the window ended
(`model_context_window_exceeded`), ends the turn at once with the outcome above (CLI: an
error line saying compaction is owned by the host, exit 1; ACP: `data.kind:
"context_limit"`). Tool calls in a cut answer are not run and are answered as such, so the
next prompt can be sent. Nothing is removed. Result caps and the meter stay as they are. An
explicit `--compact-at` above `0` cannot be combined with it.

## Limits of one prompt

| Limit | Default | When it is reached |
| --- | --- | --- |
| Model requests (`--max-turns`) | 100 | outcome `max_turns` |
| Retries of model requests, summed (`--max-retries`) | 20 | outcome `budget_exceeded`, `retries: ...` |
| Wall time (`--max-wall-secs`) | none | outcome `budget_exceeded`, `wall_time: ...` |
| Tokens (`--max-turn-tokens`) | none | outcome `budget_exceeded`, `tokens: ...` |
| Cost (`--max-turn-cost`) | none | outcome `budget_exceeded`, `cost: ...` |
| The same tool calls with the same input and the same results, in a row (`--loop-limit`) | 8 rounds | outcome `loop_detected` |

The defaults stop only turns that are not getting anywhere: a provider that keeps failing
(each request is retried up to five times by its client; the cap bounds the sum) and a
model that repeats itself. A call that is repeated with a result that changes (a log that
grows, a poll) is not a loop. Wall time, tokens and cost are checked before each model
request: a request or a tool call that is running is not cut short. A cost cap needs a
known cost (reported by the server, or a list price); for a model without one the session
says once that the cap cannot be enforced. A turn that is stopped keeps what it did, and
the next prompt has its own budget. For `crab acp` the flags and variables apply to
every session of the process; a client cannot set them per session.

## Project instruction files

When a session starts, crab reads `AGENTS.md` and `CLAUDE.md` from the root of every
mounted host directory (`--rw`, `--ro`, `--mount-host`) and gives them to the model with the
first prompt, each under its path in the sandbox (`/work/app/AGENTS.md`). The start-up output
lists what was loaded:

```text
project instructions: /work/app/AGENTS.md (3.1 KiB)
project instructions: /work/kit/CLAUDE.md (truncated: first 32.0 KiB of 51.4 KiB)
```

- **A mounted repository can steer the agent.** These files are read on the host and put
  into the conversation, so whoever can write `AGENTS.md` or `CLAUDE.md` in a directory you
  mount decides part of what the model is told, including in a read-only mount. The agent
  also writes to read-write mounts, so a session can leave instructions for the next one.
  The model is told the files are project content and do not override your requests; that
  is a request to the model, not a guarantee. What bounds the damage is the sandbox: the
  mounts, their modes and the network policy. Mount only directories you would run code from.
- **Size cap.** At most 32 KiB per file and 96 KiB per session. A file that is cut is
  followed by a note in the conversation saying how much is shown and that the rest can be
  read with `file_read`; files past the session limit are not loaded and a warning says so.
- **Only files inside the mount.** A regular file, or a link to another file of the same
  directory, by its plain name (`CLAUDE.md` linked to `AGENTS.md` is loaded once). Any other
  link (an absolute target, one with a `/` or `..` in it, a link to a link) is not
  followed, and neither is anything that is not a regular file (a FIFO, a device). The
  files are opened through the directory that was checked, without following links, so a
  directory or file that is swapped for a link while the session starts is not read either.
  `@file` imports inside these files are not expanded.
- **Placement.** The files go into the first user message of the conversation, never the
  system prompt, which stays the same bytes for the whole session, so the cached prefix
  does not move. (A resume builds the system prompt again from the same facts; with
  `--port` the host addresses in it are new.) The files are a snapshot: a resume replays the
  stored message, and the files as they are now are used only for a conversation that
  starts in that run (after `/reset`).
- Workspaces mounted by name (`-w`, `--mount`) are not searched.

## Skills

A skill is a directory with a `SKILL.md`: instructions for one kind of task. The model gets a
short index when a conversation starts, one line per skill, and reads a skill's `SKILL.md`
with `file_read` when a task matches it. A skill costs nothing until it is used: no tool is
added, so the fixed prefix (system prompt and tool definitions) does not grow, and a
`SKILL.md` too large for one result is cut like any other file, with the line range
(`offset`, `limit`) to read the rest.

```text
<root>/.agents/skills/<name>/SKILL.md
```

```markdown
---
name: deploy
description: Ship the app to production. Use when the user asks for a release.
---
# Deploy
…
```

`name` defaults to the directory name. `description` is required and is cut to one line of
at most 300 characters (`…`); a `description` may be plain, `"JSON-quoted"`, `'single-quoted'`
or a `>` / `|` block. A directory without front matter or without a description is skipped
(the CLI prints why).

**Where skills are looked for.**

| Front end | Roots, in order (the first skill of a name wins) |
| --- | --- |
| `crab acp` | `<dir>/.agents/skills` for the session's `cwd`, then each of `additionalDirectories`. **Never** `$HOME` and never the state root: a host that stages a skill root gets that root and the project, and no second set of skills of the user's. |
| CLI and REPL | `<dir>/.agents/skills` of every mounted host directory (`--rw`, `--ro`, `--mount-host`), then the user's `<state root>/agent/skills/<name>/SKILL.md` (flat) |

The user's directory lies inside the state root, which holds the keys and no mount may
overlap, so a session mounts a **copy** of it read-only at `/sandcrab/skills`: a managed
workspace named `skills-<digest of the content>`, written once and never changed (a changed
directory makes a new one; copies nobody has mounted and that are over ten minutes old are
removed). Links and special files are not copied, up to 512 files and 16 MiB. It is not part
of the session's mounts, so adding a skill does not make `--resume` see other mounts, and not
part of the system prompt. When a mount of the session already covers `/sandcrab/skills`, the
user's skills are not offered (a warning says so).

**The index.** One text block of the first user message, after the project instructions,
never the system prompt (skill names and descriptions come from the project, like `AGENTS.md`):

```text
<available_skills>
Skills are instructions for particular kinds of task, kept in files. … read its SKILL.md
with file_read before you start …
- deploy (/work/app/.agents/skills/deploy/SKILL.md): Ship the app to production. …
</available_skills>
```

Each line is `- <name> (<path the model can read>): <description>`; the path is the one in the
sandbox (the host path itself under `acp --host-sandbox`). The block is at most 8 KiB (about
1,900 `o200k_base` tokens; 10 skills with 150-character descriptions take about 600, and the
text around the list about 75); skills that do not fit are counted in a closing line. No skills:
no block. The bench (`the_skill_index_is_bounded_and_costs_nothing_without_skills`) holds the
ceilings.

**Resume.** The stored conversation keeps the index it was given, byte for byte, so the prompt
cache is not disturbed. If the skills found now differ from the newest index in it (added,
edited, moved or all removed), the next prompt gets one more block,
`<skills_updated>` with the whole new index (or "No skills are available any more"), next to the
resume note. Nothing is added when they are the same. `session/load` does not replay either
block to the client.

**Compaction.** The newest index (or update) stays at the front of the compacted history,
after the project instructions and before the summary; a cleared one is dropped; neither is
taken for something the user wrote in the summary's `<user_message>` list.

**For a host that stages skills (ACP).** Put the skills at `<root>/.agents/skills/<name>/SKILL.md`,
name `<root>` in `additionalDirectories` and, to keep it read-only, in
`_meta.sandcrab.readOnlyDirectories`. Nothing else is needed, and nothing has to go into
`systemPrompt`. A host that wants to do it itself says `hostOwned: ["skills"]` (or
`--host-owned skills`): then nothing is looked for, mounted or added.

## Serve mode

`crab serve` is the same agent behind a local HTTP server that speaks the OpenAI
Responses API. It is the third front end, next to the command line and `crab acp`.
One process serves any number of sessions. Each session has its own engine and a lazy
sandbox, started by the first tool call that needs one.

```sh
crab serve                                     # Unix socket at <state root>/agent/serve.sock
crab serve --allowed-roots ~/src:/data         # requests may mount host directories below these
crab serve --listen 127.0.0.1:8080 --bearer-token-file ~/.config/sandcrab/token
```

**Backend.** `serve` picks its backend once at start, with the same rule as the command line:
`--backend` or `SANDCRAB_BACKEND`, then the saved default, then the platform default
(libkrun on Apple Silicon macOS, Docker elsewhere). It prints the choice and its
capabilities at start and stops when the backend is not ready. It never falls back, and a
request cannot choose a backend. The provider and model are settled at start too (flags,
then variables, then saved settings). `--provider chatgpt` is refused, signed in or
not: the Sign in with ChatGPT terms do not allow giving other programs an API on a person's plan
([Provider `chatgpt`](#provider-chatgpt-your-chatgpt-plan)).

**Session flags.** A served session's sandbox comes from the request (`sandcrab.template`,
`sandcrab.cwd`, `sandcrab.mounts`) and `--allowed-roots`, not from the flags that shape a
command-line session: `--network`, `--port`, `--env`, `--cwd`, `--workspace`, `--rw`, `--ro`,
`--mount` and `--mount-host` are parsed but not applied (the template's network policy is
used), and `--host-owned` is ignored too ([Host-owned features](#host-owned-features)).
`--template` is the default the request may override.

**Listeners.**

- By default, a Unix socket at `<state root>/agent/serve.sock` (`--socket`,
  `SANDCRAB_AGENT_SERVE_SOCKET`). Its directory is created with mode `0700` and the socket
  has mode `0600`. Only peers with the daemon's own uid are served. A stale socket of a
  dead daemon is replaced; a live one makes `serve` stop.
- `--listen ADDR` (`SANDCRAB_AGENT_SERVE_LISTEN`) uses TCP instead. The address must be
  loopback, and a bearer token is required: `--bearer-token` (`SANDCRAB_AGENT_SERVE_TOKEN`)
  or `--bearer-token-file`. Every request must then carry `Authorization: Bearer <token>`
  or gets `401`. On the Unix socket a token is optional, and checked when one is set.
- A failed accept (for example out of file descriptors) is logged, and the listener tries
  again 100 ms later. SIGTERM or SIGINT closes every live session (and its sandbox) before
  the process exits.

The server is single-user. A client that passes its checks (on the Unix socket: the same
user as the server, plus the bearer token when one is set; on the loopback TCP listener,
which always needs a token: the bearer token) can list, read, resume, cancel and delete
every stored session in the server's sessions directory. With the default directory, that
includes sessions created by the CLI.

**Host mounts.** `--allowed-roots` (`SANDCRAB_AGENT_ALLOWED_ROOTS`, `:`-separated) lists the
directories that requests may mount from. Each must be an existing absolute directory. With
none, no request may mount anything, and a request that asks gets `400`. A mount (`sandcrab.mounts`:
`host`, `guest`, `read_only`) must lie below an allowed root, outside the state root and the
sessions directory. Its guest path must be normalized and must not cover a system directory
of the guest (`/usr`, `/etc`, `/run`, `/var/run`, `/var/lock`, ...). Below `/run`, only a folder on a
removable drive is allowed (`/run/media/<user>/<drive>/<folder>`).

**Timeouts.**

| Flag | Variable | Default | Meaning |
| :--- | :--- | :--- | :--- |
| `--sandbox-idle-timeout` | `SANDCRAB_AGENT_SANDBOX_IDLE_TIMEOUT_SECS` | `300` | Stop a session's sandbox after this many seconds without a turn. The next tool call starts a new one. `0`: never. |
| `--session-idle-timeout` | `SANDCRAB_AGENT_SESSION_IDLE_TIMEOUT_SECS` | `300` | Close a live session (engine, sandbox, journal lock) after this many seconds without a turn. Its next request resumes it from its journal. `0`: never. |
| `--caller-tool-timeout` | `SANDCRAB_AGENT_CALLER_TOOL_TIMEOUT_SECS` | `300` | How long a call of one of the caller's own tools waits for its output. Past that, the model is told it timed out and the turn goes on. |

`--sessions-dir` (`SANDCRAB_AGENT_SESSIONS_DIR`) moves the session store. It must be private
to the daemon's user.

### Routes

| Route | What it does |
| :--- | :--- |
| `POST /v1/responses` | Run a turn. `stream: true` answers with server-sent events, and `background: true` answers at once with a `queued` response. |
| `GET /v1/responses/{id}` | The response as it stands. With `?stream=true[&starting_after=N]`, its events after `N`, then live ones until it ends. A finished response is replayed from the session's stored events, after a restart too. |
| `POST /v1/responses/{id}/cancel` | Cancel a running response. Cancelling it again answers the same. A response that already finished gets `400`. |
| `GET /v1/models` | `crab` (an alias of the configured model; `sandcrab-agent` is still accepted), the configured model, and the known Anthropic models when the provider speaks the Anthropic API. |
| `GET /v1/sessions`, `GET /v1/sessions/{id}` | Stored sessions, with `active` (live in this daemon) and `last_response_id`. |
| `PATCH /v1/sessions/{id}` | `{"title": string or null}`. It works on a live session, mid-turn too. |
| `DELETE /v1/sessions/{id}` | Close the session (and destroy its sandbox) if live, then delete it from the store. |

Every response carries `X-Sandcrab-Session-Id`, and the request's `metadata` is left as it
is.

### Sessions

A request continues a session by `previous_response_id`, by `sandcrab.session_id`, or by
outputs for calls of the caller's own tools (`function_call_output`) that a live session
waits for. Anything else starts a new session. A session that is not live (after a restart,
or closed while idle) is resumed from its journal. A continued session keeps the sandbox it
was made with: a request that leaves out `sandcrab.template`, `sandcrab.cwd` or
`sandcrab.mounts` gets the session's, and one that sends a different value gets `409`. It
keeps its model, too.

A request that ends in tool outputs, with no call waiting for them and no
`previous_response_id` or `session_id`, starts a new session from that explicit history.
That covers outputs that come after a timeout, a restart, or from calls another server made.
Outputs alone, with no history, then get `409`.

`409` answers:

- a request for a session that has a running response, a turn still running (after a
  caller-tool timeout), or calls waiting for the caller's outputs;
- outputs for calls that are not waiting, that belong to different sessions, or whose call
  ID is ambiguous without `previous_response_id`;
- a request whose `template`, `cwd` or `mounts` differ from the session's;
- a session whose journal another process holds.

Requests for one session are handled one at a time. Different sessions never wait for each
other, even while one is closing its sandbox or compacting.

### One request lifecycle (Responses)

One request is one turn, or the continuation of one. There is no approval step in `serve`: a
tool call runs as soon as the model asks for it, and the bearer token or the socket's
permissions are the access control.

1. **Request.** `POST /v1/responses` with `input`, and optionally `instructions`, `tools`,
   `stream: true`, `background: true`, `sandcrab.template`, `sandcrab.cwd`,
   `sandcrab.mounts`, and `previous_response_id` or `sandcrab.session_id` to continue a
   session. The function tools in `tools` become caller tools; the Sandcrab tools are
   always there.
2. **Session.** Without a session reference (and without trailing `function_call_output`
   items) a new session starts in the store, with a lazy sandbox: no sandbox until a tool
   call needs one. With one, the live session is used or the stored one is resumed from its
   journal, and a request whose `template`, `cwd` or `mounts` differ from the session's is
   `409`.
3. **Answer.** The response is streamed as server-sent events (`response.created`, text and
   function-call deltas, `response.completed`) when `stream: true`, else returned as one JSON
   response when the turn ends. With `background: true` the answer is `queued` immediately
   and `GET /v1/responses/{id}` (or `?stream=true`) follows it.
   `POST /v1/responses/{id}/cancel` cancels it.
4. **Tools.** Sandbox tools go through `crabd`. A caller tool is announced as a
   `function_call` output item: the response ends there, and the turn stays active while it
   waits for the caller.
5. **Caller round trip.** The client sends the `function_call_output` items back, with
   `previous_response_id` or `sandcrab.session_id`. The same session continues with its
   sandbox, mounts and model. `--caller-tool-timeout` (300 s) bounds the wait: after it the
   model is told the call timed out and the turn goes on. Outputs with no waiting call and no
   history are `409`.
6. **End.** The response ends `completed` with usage, `incomplete` at a limit, `failed` on an
   error, or `cancelled`. Every answer carries `X-Sandcrab-Session-Id`. The session stays in
   the store; after `--session-idle-timeout` it is closed and the next request resumes it from
   its journal ([sessions.md](sessions.md)).

**Transport security.** The default Unix socket is `0600` in a `0700` directory and serves
only the daemon's own uid; the loopback TCP listener always requires a bearer token
(see Listeners above). The server is single-user: a client that passes those checks can
list, read, resume, cancel and delete every stored session of that user, the CLI's included.

**Provider restrictions.** `chatgpt` is refused, signed in or not ([Provider
`chatgpt`](#provider-chatgpt-your-chatgpt-plan)). `serve` chooses one backend at start and a
request cannot change it; `--host-owned` and `settings.json`'s `host_owned` are ignored
([Host-owned features](#host-owned-features)).

## ACP mode

`crab acp` is the same agent behind the [Agent Client Protocol](https://agentclientprotocol.com)
(version 1): a host program (an editor, an orchestrator) starts the process and speaks
newline-delimited JSON-RPC 2.0 on its stdin and stdout. Stdout carries protocol messages
only; logs go to stderr. One process serves one client and any number of sessions; each
session has its own sandbox, created when the session is opened and destroyed when it is
closed, when stdin ends, or on SIGTERM / SIGINT / SIGHUP / SIGQUIT (exit code 128 + signal). Every
one of these ends the process within 8 seconds, and a process that is killed outright
(SIGKILL) does not leave its Docker sandbox running:
[Stopping the process](#stopping-the-process-and-what-a-kill-leaves).

### Launching it

```sh
crab --backend docker --template base acp
```

The backend is explicit, by `--backend` or `SANDCRAB_BACKEND`: without one (and without
[`--host-sandbox`](#host-sandbox-mode---host-sandbox)) the process exits with an error
before it reads a message. It never picks one, and the command line's
saved settings (default backend, provider, model, keys saved by `/login`) are not read in
ACP mode. Docker and libkrun can
mount a session's directories; Firecracker cannot (block volumes only), and `session/new`
says so.

Everything can come from the environment, so a host that passes an exact environment and no
secret on the command line needs only `crab acp`:

| Variable | Meaning |
| :--- | :--- |
| `SANDCRAB_AGENT_PROVIDER` | `anthropic`, `openai-compatible`, `opencode-go`, `openrouter`, `subq`, `openai` (the OpenAI API over Responses) or `chatgpt` (the sign-in `crab login chatgpt` saved for the same user and state root; not with `--host-sandbox`, see below). Unset: the one of `ANTHROPIC_API_KEY`, `OPENCODE_API_KEY`, `OPENROUTER_API_KEY`, `SUBQ_API_KEY` that is set |
| `SANDCRAB_AGENT_BASE_URL` | The provider's API base URL. Required for `openai-compatible` (it ends with the version segment, `.../v1`); the presets have their own. Needs a named provider. For `anthropic`, `ANTHROPIC_BASE_URL` is read too |
| `SANDCRAB_AGENT_API_KEY_ENV` | The **name** of the variable that holds the API key. Default by provider: `ANTHROPIC_API_KEY`, `OPENAI_API_KEY` (`openai-compatible` and `openai`), `OPENCODE_API_KEY`, `OPENROUTER_API_KEY`, `SUBQ_API_KEY`; `chatgpt` reads no key and refuses this variable |
| `SANDCRAB_AGENT_WIRE_API` | `openai-compatible` only: `chat` (default) or `responses` |
| the key variable | The API key itself. Needed to open a session, except for `openai-compatible` when no key variable is named (a local server) |
| `SANDCRAB_AGENT_MODEL` | The model a new session starts with. Required for every provider but `anthropic` (`claude-sonnet-5-5`) |
| `SANDCRAB_AGENT_ECHO_REASONING` | OpenAI-compatible providers: `1` sends the model's reasoning back with its earlier messages, `0` does not. Default: on for `openrouter` |
| `SANDCRAB_AGENT_CACHE_CONTROL` | OpenAI-compatible providers: `1` sends `cache_control` breakpoints, `0` does not. Default: on for `openrouter` with an `anthropic/` model |
| `SANDCRAB_AGENT_EFFORT` | Effort, as for the CLI |
| `SANDCRAB_BACKEND` | `docker`, `libkrun` or `firecracker`. Docker and libkrun mount a session's directories; Firecracker has no host mounts (block volumes only), so `session/new` refuses directories on it |
| `SANDCRAB_AGENT_HOST_OWNED` | Features the host provides, comma-separated. `isolation` is refused unless the process was started with `--host-sandbox` ([Host-owned features](#host-owned-features)) |
| `SANDCRAB_HOME` | State root (template pins, artifacts, journals). Default `~/.sandcrab` |
| `SANDCRAB_AGENT_SESSIONS_DIR` | Where session journals go, when they should not live under the state root (a per-run directory, say). Default `<state root>/agent/sessions` |
| `SANDCRAB_AGENT_ALLOWED_ROOTS` | Directories a session may work in, separated by `:` (absolute, existing). Set: a `cwd` or additional directory that is not one of them or inside one is refused. Unset: the client decides. See [Sessions and their directories](#sessions-and-their-directories) |
| `SANDCRAB_HOST_PROXY_KEY_VARS` | `--host-sandbox` only: a comma-separated list of the standard key variables (`ANTHROPIC_API_KEY`, `OPENAI_API_KEY`, `OPENROUTER_API_KEY`, `OPENCODE_API_KEY`, `SUBQ_API_KEY`) of **other** providers that hold scoped proxy tokens and may reach `bash` and `process_start`. The resolved key variable, the active provider's standard variable and any variable carrying the model key's value are still removed. Listing a real secret hands it to the model's commands. Read at start. See [Host-sandbox mode](#host-sandbox-mode---host-sandbox) |
| `SANDCRAB_AGENT_ACP_MODE` | The mode a session starts in: `ask` (default) or `auto` |
| `HTTPS_PROXY`, `HTTP_PROXY`, `ALL_PROXY`, `NO_PROXY` | The proxy for requests to the model API (see [Redirects and proxies](#precedence)). Never used for MCP servers |
| `SANDCRAB_AGENT_PERMISSION_TIMEOUT_SECS` | How long the client has to answer a permission request (default 600) |
| `SANDCRAB_AGENT_MCP_CONNECT_TIMEOUT_SECS` | How long `session/new` waits for the session's MCP servers before it fails (default 20) |
| `SANDCRAB_AGENT_MCP_CALL_TIMEOUT_SECS` | How long one call of an MCP tool may take (default 120) |
| `SANDCRAB_CRABD` | Host path of the static `crabd` |
| `RUST_LOG` | Log filter for stderr |

`--template`, `--templates-dir`, `--network`, `--env`, `--max-turns`, `--max-tokens`, the
context and limit flags (`--context-window`, `--compact-at`, `--max-retries`,
`--max-wall-secs`, `--max-turn-tokens`, `--max-turn-cost`, `--loop-limit`, ...) and
`--crabd` go before `acp` and mean what they mean for the CLI. The workspace, mount, port,
prompt and resume flags are not used: sessions say what they need.

The provider is settled exactly as on the command line ([Model providers](#model-providers),
the same code), with one difference: every variable is read from the **process environment
only**. ACP mode looks for no `.env` file, and `--env-file` is not used. The provider flags
(`--provider`, `--base-url`, `--api-key-env`, `--model`, `--echo-reasoning`,
`--cache-control`) work before `acp` and win over their variables; the key itself has no
flag, so it is never on a command line. A host on an OpenAI-compatible endpoint sets:

```sh
SANDCRAB_AGENT_PROVIDER=openai-compatible
SANDCRAB_AGENT_BASE_URL=https://llm.example.com/v1
SANDCRAB_AGENT_API_KEY_ENV=HOST_LLM_KEY     # optional; default OPENAI_API_KEY
HOST_LLM_KEY=...
SANDCRAB_AGENT_MODEL=openai/gpt-5.4-nano
SANDCRAB_BACKEND=docker
```

What happens when the provider cannot be settled:

| Problem | Result |
| :--- | :--- |
| The key variable is unset or empty, or no provider is named and no key is set | The process runs. `session/new`, `session/resume` and `session/load` fail with `-32000`, `Authentication required: <VAR> is not set in the agent's environment (the key for provider <name>)`: the variable named is the one this process reads |
| Provider `chatgpt` and no sign-in file for this user and state root | Like a missing key: the session methods fail with `-32000` and the message says to run `crab login chatgpt` as the user the agent runs as |
| Provider `chatgpt`: the tools run as the agent's own user, who can read the ChatGPT sign-in (`chatgpt.json`) | The process exits with code 1 and says that provider chatgpt is not available with `--host-sandbox` |
| Anything else: an unknown provider, a base URL without a provider or with user info, `openai-compatible` without a base URL, no model where there is no default, more than one hosted key and no `SANDCRAB_AGENT_PROVIDER` | The process exits with code 1 and the reason on stderr, before it reads a message: no session could work |
| `SANDCRAB_AGENT_ALLOWED_ROOTS` names a path that is relative, missing or not a directory | The same: exit code 1 at start |
| The sessions directory cannot be created or written, or belongs to another OS user (two users on one state root) | The same: exit code 1 at start, naming the directory. Each OS user needs its own `SANDCRAB_HOME` or `SANDCRAB_AGENT_SESSIONS_DIR` |

The chosen provider, base URL, model and the **name** of the key variable are printed once
on stderr (not for `anthropic` by its own key). The key is in no log line, error or update.

### Host-sandbox mode (`--host-sandbox`)

```sh
crab acp --host-sandbox
```

For a host program that **already runs `crab` inside isolation of its own** (a
container, a per-run user, a sandbox), where no backend can start: no `/dev/kvm`, no Docker
socket, no nesting. The session's tools then run in the `crab` process itself, through
the same native tool code `crabd` runs (`sandcrab-guest`), on the machine and file system
that process sees. There is no Sandcrab sandbox and no `crabd`. This is the second
deliberate exception to "every tool goes through `crabd`" ([AGENTS.md](../AGENTS.md) §2).

**Isolation comes entirely from the caller.** Commands run as the user of the `crab`
process, see what it sees and reach what it reaches on the network; nothing here confines
them. The model key sits in the same process as the tools: it is left out of the
environment of `bash` and `process_start` programs. By default, the agent removes the
resolved key variable and the standard variables `ANTHROPIC_API_KEY`, `OPENAI_API_KEY`,
`OPENROUTER_API_KEY`, `OPENCODE_API_KEY`, and `SUBQ_API_KEY`, and any other variable whose
value equals the resolved model key.

An embedding host can set `SANDCRAB_HOST_PROXY_KEY_VARS` to a comma-separated list of
standard variables whose inherited values the host has verified are scoped proxy tokens.
The eligible variables are `ANTHROPIC_API_KEY`, `OPENAI_API_KEY`, `OPENROUTER_API_KEY`,
`OPENCODE_API_KEY`, and `SUBQ_API_KEY`. The agent still strips the resolved key variable,
the active provider's standard key variable, and any variable carrying the resolved model
key. Listing another provider's real secret hands it to the model's commands. The list is
read at process startup.

A program running as the same user can still read the agent's environment from
`/proc/<pid>/environ`. **Hand this process scoped proxy tokens only.**

Every other variable of the `crab` process not carrying the model key's value (MCP
tokens, cloud credentials) is inherited by `bash` and `process_start` programs. A key saved by `/login` under `<state root>/agent/`
(mode 0600) is readable by `file_read` and `bash` as the same user, even though ACP mode does not use
it. So is a ChatGPT sign-in, `<state root>/agent/chatgpt.json`: with that file, a program holds a refresh
token for the plan. So start `crab` in this mode with no saved keys **and no ChatGPT sign-in** in its state
root, and only scoped proxy tokens in its environment.

How it is kept explicit:

- It is a flag of `crab acp` only. The interactive `crab` does not accept it, and
  `sandcrab-core`, `sandcrab-sdk` and `sandcrab server` have no backend without a sandbox.
- Never a default and never a fallback: without the flag, ACP mode still needs a backend
  and fails without one.
- Every start prints, on stderr: `crab: host-sandbox mode (tools run in this process;
  caller owns isolation)`.
- It is refused, with exit code 1 before a message is read, together with `--backend` or
  `SANDCRAB_BACKEND`, `--fake-executor`, and the flags it could not honour: `--template`,
  `--network` (this process cannot apply a network policy to its tools) and `--env`.
- A build without the cargo feature `host-sandbox` (on by default) refuses the flag.

**Prebuilt static binary.** Each release also ships
`crab-<version>-<arch>-unknown-linux-musl.tar.gz` for `x86_64` and `aarch64` (with a
`.sha256`, and in the release's `SHA256SUMS`): one static musl `crab` (with a `sandcrab-agent` link) built with
`--no-default-features --features host-sandbox`, plus `LICENSE`. During 0.5.x the same binary also ships as
`sandcrab-agent-<version>-<arch>-unknown-linux-musl.tar.gz` for hosts that pin that name. It needs no shared library,
so it runs in containers whose glibc is older than the `*-linux-gnu` archives need (2.39),
such as `debian:bookworm-slim`. It has no backend: only `crab acp --host-sandbox` works.
Build it yourself with `scripts/package-crab-musl.sh` ([ci.md](ci.md#releases-releaseyml)).

What stays the same: the provider and its variables, `SANDCRAB_AGENT_ALLOWED_ROOTS`, the checks of
a session's directories, the sessions directory and its journals (`session/resume` and
`session/load` work; the journal records template `host` and backend `host-sandbox`),
`AGENTS.md` / `CLAUDE.md`, the modes and permission requests, MCP tools, cancellation, the
exit bounds. Not needed: `--template`, `SANDCRAB_CRABD`, a Docker daemon; there is no sweep
of earlier sandboxes and no orphan watcher. `SANDCRAB_HOME` is still the state root the
journals live under.

`SANDCRAB_AGENT_ALLOWED_ROOTS` still checks only the directories a session names (`cwd` and
additional directories); it does not confine the tools. `bash`, `file_read` and `download`
reach everything the agent's user can, `/proc/self/environ` included.

What differs from a sandbox:

- Directories are used where they are, not mounted. `_meta.sandcrab.readOnlyDirectories` is
  enforced for the file tools that change something (`file_write`, `file_edit`,
  `file_delete`, `file_move`, `upload`): a target inside a read-only directory, by its path
  or through symlinks, fails with `path_not_allowed`. `bash` and `process_start` programs
  can still write there: only the caller's isolation (a read-only mount) prevents that.
- `session/cancel` stops a running `bash` by its process group (`SIGTERM`, 500 ms,
  `SIGKILL`) and the model gets what it printed with `"cancelled": true`. A descendant that
  left the group (`setsid`) is not stopped.
- When a session closes (also at the end of stdin or on a signal) every `process_start`
  program it started is stopped. A `crab` killed with `SIGKILL` stops nothing: the
  caller's isolation has to end what is left.
- The system prompt tells the model that its tools run in the caller's environment, with no
  template, instead of describing a Sandcrab sandbox.
- A caller whose egress goes through a proxy sets `HTTPS_PROXY` as usual; credentials in its
  URL (`http://user:pass@proxy:port`) are sent as Basic `Proxy-Authorization` on the tunnel
  to the model API.

### Sessions and their directories

`session/new` takes `cwd`, `additionalDirectories`, `mcpServers` and an optional
`systemPrompt` in `append` mode (its text is added after the agent's own system prompt).

- Every directory must be absolute and exist. Paths are made canonical (symlinks resolved)
  and mounted **at the same path** inside the sandbox, so a path means the same thing to the
  client and to the model. `cwd` is the working directory.
- All of them are read-write, except those listed in `_meta.sandcrab.readOnlyDirectories`
  (a list of paths that are also in `additionalDirectories`). `cwd` cannot be read-only.
- A directory inside another one of the session is covered by that mount when both have the
  same mode. Different modes cannot nest: that request is refused, not quietly widened.
- Nothing else of the host is visible, and the state root can never be mounted. At most 16
  mounts.
- **The operator's bound.** By default the client decides which directories a session gets,
  and the client is trusted with that. A deployment where it should not be sets
  `SANDCRAB_AGENT_ALLOWED_ROOTS` on the process (`/srv/spaces/a:/srv/shared`): every directory
  of a session, after links are resolved, must then be one of the listed ones or inside
  one. Anything else fails `session/new`, `session/load` and `session/resume` with
  `-32602`, `data.kind` = `directory_not_allowed`. The listed roots are made canonical
  once, at start.
- `AGENTS.md` / `CLAUDE.md` of these directories are loaded as [project instruction
  files](#project-instruction-files), as on the command line.
- The sandbox starts in the background: `session/new` answers at once, and the first tool
  call waits for it. A sandbox that cannot start fails the running prompt with an error
  (`data.kind` = `sandbox_unavailable`), and every later one.

Sessions are journaled like CLI sessions. `session/resume` continues one by id in a new
sandbox, without output; `session/load` does the same and first replays the conversation as
`user_message_chunk`, `agent_message_chunk`, `agent_thought_chunk` and tool call updates.
Both take the same parameters as `session/new` plus `sessionId`; the directories given are
the ones mounted (the stored ones are not consulted), and the system prompt is built again
from them. One process at a time holds a session: a second one is refused. The journal is
read after it is locked, and only an incomplete last line (a torn write) is cut off; a
complete last line that this version cannot read fails the open and is left alone. A session stays
on the provider it ran on (a history is not portable between wire APIs): opening it from a
process on another provider fails with `-32602`, `data.kind` = `provider_mismatch`.

When the host owns sessions (`--host-owned sessions` at start, or `sessions` in
`initialize`'s `hostOwned`: [Host-owned features](#host-owned-features)), nothing is
journaled: `initialize` answers `loadSession: false` without
`sessionCapabilities.resume`, and `session/load` and `session/resume` fail (sessions are
not saved on this host). With `sessions` at start, the state root's session directory is
not checked; `--sessions-dir` cannot be combined with it.

### Modes and permissions

| Mode | Behaviour |
| :--- | :--- |
| `ask` (default) | Before a call that can change something, the client gets `session/request_permission` |
| `auto` | Every call runs without asking |

The mode is reported in `modes.currentModeId` of the session answers, set with
`session/set_mode` (answered with `{}` after a `current_mode_update` notification, also when
the mode did not change) or with the `mode` config option, and never changes by itself.

In `ask`, these never ask: `file_read`, `list_dir`, `glob`, `grep`, `process_poll`,
`process_list`, `download`. Everything else does: `bash`, `file_write`, `file_edit`,
`file_delete`, `file_move`, `process_start`, `process_stdin`, `process_kill`, `upload`, and
every MCP tool (what it does is not known here; a host that wants its own tools to run
unasked answers these requests itself: [the frames](#what-a-host-sees-of-its-own-tools)).
The request names a call that was already announced (`tool_call`, status
`pending`) and repeats its title, kind, locations, diff, raw input and `_meta`. The options are
`allow_once`, `allow_always` (that tool, for the rest of the session) and `reject_once`.
A rejection, a `cancelled` outcome, an error answer or no answer within the time limit
all mean the call is not run: the model gets a `permission_denied` error result and the turn
goes on. An allowed call moves to `in_progress`.

Permissions decide what runs; the sandbox decides what a run can reach. `auto` inside a
sandbox with one read-write directory is still confined to that directory.

### Config options

`session/set_config_option` with `configId` `model` switches the model from the next
request on and answers with all `configOptions`, the new `currentValue` among them. The
provider, its base URL and its key stay: only the model id changes. Any well-formed model id
is accepted, on every provider (`openai/gpt-5.4-nano`, `vendor/model:tag`): letters, digits
and `._:/@[]-`, at most 128 characters; the provider decides whether it exists, and a
request for an unknown model fails that prompt. The values offered are the configured model
and, on `anthropic`, a few Claude ids; on the other providers only the configured one (their
catalogues are not known here). On `opencode-go`, a switch starts a new provider-side
conversation id (`x-opencode-session`), so the prompt cache starts again.
`configId` `mode` is the same as `session/set_mode`.

### What a prompt produces

| Update | When |
| :--- | :--- |
| `agent_message_chunk`, `agent_thought_chunk` | Text and thinking as they stream, with a `messageId` per block |
| `tool_call` | A call starts: `toolCallId`, `title`, `kind`, `status`, `locations`, `rawInput`, for edits a `diff` in `content`, the tool's name in `_meta.sandcrab.toolName` (for an MCP tool also `mcpServer` and `mcpTool`) |
| `tool_call_update` | `in_progress` after an approval; `completed` or `failed` with the output as text `content` and as `rawOutput` |
| `usage_update` | After every model request: `used` (tokens the conversation takes of the context window), `size` (the window), `cost`. Also after a compaction, then with `_meta.sandcrab.compaction` (`reason` `auto` / `manual` / `overflow`, `method` `stubbed` / `summary` / `dropped`, `messagesBefore`, `messagesAfter`, `tokensBefore`, `tokensAfter`) and the smaller `used` |
| `compaction_update` | Only when the client advertised `clientCapabilities.session.compaction` and compaction is not host-owned (the agent says so in `agentCapabilities._meta.sandcrab.compactionUpdates`). One compaction: `status` `in_progress`, then one `completed`, `failed` or `cancelled`, with the same `compactionId` (`cmp_` and 32 hex digits). `_meta.sandcrab` carries `reason` (`auto` / `manual` / `overflow`) and, on `completed`, `method`, `tokensBefore` and `tokensAfter`; on `failed`, `nothingToCompact: true` when the conversation was too short. The `usage_update` just before `completed` has `used` = `tokensAfter` and no `_meta`; without the capability the `usage_update` above is all that is sent |
| `available_commands_update` | After the answer to `session/new`, `session/load` and `session/resume`: the `compact` command (not when compaction is host-owned) |
| `current_mode_update` | After `session/set_mode` |

Kinds: `execute` (`bash`, `process_*`), `read` (`file_read`, `list_dir`, `download`), `edit`
(`file_write`, `file_edit`, `upload`), `delete`, `move`, `search` (`glob`, `grep`), `other`
(MCP tools). An edit's diff is the replaced fragment (`oldText` → `newText`), not the whole
file; a new file has `oldText: null`. Long values are cut. Every call that starts ends
exactly once, also when its turn is cancelled (`failed`).

Each model request's update carries `_meta.sandcrab.usage` in the same shape as the prompt
answer's `usage`. It counts that request's uncached `inputTokens`, `cachedReadTokens`,
`cachedWriteTokens`, `outputTokens` and `totalTokens`, even when the cost is unknown.
Compaction notifications omit this object.

`cost.amount` (USD) is the cost of the **whole session**, earlier runs of a resumed session
included; `_meta.sandcrab.runCostUsd` is the cost since this process started. A cost is what
the server says it charged when it says so (`usage.cost`, as OpenRouter sends it), else the
list price of a known Claude model. When neither exists for a model the session used,
`cost` is left out and `_meta.sandcrab.costKnown` is `false`: no number is made up. When a
model was served both with and without a reported cost, the unreported part is added at its
list price. Attempts that failed and were retried are in no total: no provider reports
them. `used` and the `usage` of the prompt answer are reported on every provider (Chat
Completions `prompt_tokens`, `completion_tokens` and cached tokens are mapped). `used` is
the provider's count for the last request plus its answer, `size` the window the session
works with (see [Context window and compaction](#context-window-and-compaction)); `size` is
never `0`.

The `session/prompt` answer carries `stopReason` and the turn's token `usage`:

| Turn ends | Answer |
| :--- | :--- |
| The model finished | `end_turn` |
| `--max-turns` model requests used up | `max_turn_requests` |
| Another limit of the prompt (retries, wall time, tokens, cost) | `max_turn_requests`, with `_meta.sandcrab.stop`: `{"kind": "budget_exceeded", "limit": "retries" \| "wall_time" \| "tokens" \| "cost", "message"}` |
| The model repeats the same calls with the same results | `max_turn_requests`, with `_meta.sandcrab.stop`: `{"kind": "loop_detected", "message"}` |
| The conversation does not fit the context window and compacting did not help | JSON-RPC error `-32603`, `data.kind` = `context_limit`. The session stays usable |
| The model refused | `refusal` |
| `session/cancel` | `cancelled` |
| The API rejects the key | JSON-RPC error `-32000` (authentication required) |
| Another model failure, or the sandbox is lost | JSON-RPC error `-32603`, `data.kind` = `model_error` (with `data.class`: `credits`, `model_unavailable`, `rate_limited`, `invalid_request`, `transient`, ...) / `sandbox_lost` |

A prompt is text, embedded text resources and resource links. One prompt runs per session
at a time; a second one is refused with `-32600`.

### One prompt lifecycle

One request is one `session/prompt`. The host reads the assistant's work as `session/update`
notifications and the turn ends with the answer to its JSON-RPC request. Nothing listens on
the network: ACP is the process's stdin and stdout.

1. **Start.** `crab acp` (or `crab --backend ... acp`) starts. Saved settings are not read:
   backend, provider, key, model and limits come from the flags before `acp` and the process
   environment, and without a backend (and without `--host-sandbox`) the process exits
   before it reads a message ([Launching it](#launching-it)).
2. **Initialize.** The client sends `initialize` with its capabilities. It may add host-owned
   features in `clientCapabilities._meta.sandcrab.hostOwned`; the answer echoes the effective
   set in `agentCapabilities._meta.sandcrab.hostOwned` and reports `loadSession` and
   `sessionCapabilities.resume` from it ([Host-owned features](#host-owned-features)).
3. **Open a session.** `session/new` with `cwd`, `additionalDirectories`, `mcpServers` and an
   optional system prompt. The directories are mounted at their own paths (or used in place
   with `--host-sandbox`), the MCP servers are connected, and the sandbox starts in the
   background: the answer does not wait for it.
4. **Prompt.** `session/prompt` carries the user's text. The agent streams
   `agent_message_chunk` and `agent_thought_chunk`, and announces each tool call as
   `tool_call` (`pending`).
5. **Permission.** In `ask` mode (the default), a call that can change something waits for
   `session/request_permission`. The client answers `allow_once`, `allow_always` or
   `reject_once`; a rejection, an error answer or no answer within `--permission-timeout-secs`
   (600) means the call does not run, the model gets a `permission_denied` result and the turn
   goes on. `auto` mode asks nothing. `session/cancel` ends the wait ([Modes and
   permissions](#modes-and-permissions)).
6. **Run and round trip.** The call runs: a sandbox tool through `crabd`, an MCP tool against
   the host's own server. `tool_call_update` reports `in_progress`, then `completed` or
   `failed` with the output. The host's MCP tools are the round trip through the host: it
   recognises them by `_meta.sandcrab.mcpServer` / `mcpTool` and answers their permission
   requests itself ([What a host sees of its own tools](#what-a-host-sees-of-its-own-tools)).
   ACP has no caller-tool pause: tools the host runs itself are MCP tools, and the
   `function_call` / `function_call_output` round trip belongs to `crab serve` and the Rust API.
7. **Answer.** The `session/prompt` answer carries `stopReason` (`end_turn`,
   `max_turn_requests`, `refusal`, `cancelled`, ...) and the turn's usage; failures are
   JSON-RPC errors with `data.kind` ([What a prompt produces](#what-a-prompt-produces)). The
   session stays open for the next prompt, and `session/close` ends it.

**Transport security.** The transport is the host's own stdin and stdout: there is no socket,
port or token to protect, and the host decides who runs the process. Stdout carries protocol
messages only; logs go to stderr. The API key comes from the environment, never from a
command-line argument, and is not echoed in an update, an error or a journal.

**Provider restrictions.** `chatgpt` uses a sign-in saved by the same user on the same state
root, and ACP never opens a browser; with `--host-sandbox` it is refused, because the tools
could read the sign-in file. ACP reads no `.env` file and no saved settings.

### MCP servers

`mcpServers` entries of type `http` (streamable HTTP) are connected when the session opens:
`initialize`, `notifications/initialized`, then `tools/list` (every page). Their tools are
offered to the model next to the sandbox tools and run from the agent process, not from the
sandbox (a sandbox without network still reaches them). stdio and legacy SSE servers are
refused by name with `-32602`.

The client is checked against the official TypeScript SDK's server
(`@modelcontextprotocol/sdk` 1.32, `StreamableHTTPServerTransport`): with sessions and
without (stateless), answering in SSE and in plain JSON.

**The configured headers** (a bearer token) are sent to that server and nowhere else: they
are in no log line, error, update or journal, redirects are not followed, a URL is shown
without its user info and query, and a result, an error or a tool description that quotes a
header value is scrubbed before the model or the client sees it. The MCP client **never
uses a proxy**, whatever `HTTP_PROXY` / `ALL_PROXY` say: the server is the host's own,
usually on loopback, and its token must not pass through a proxy meant for the model API.

**When the session opens.** All servers are connected at the same time, and each has
`SANDCRAB_AGENT_MCP_CONNECT_TIMEOUT_SECS` (default 20) for the three steps: that is the longest
`session/new` waits for MCP. A server that is down, does not answer in time, refuses the
credentials or answers nonsense fails `session/new` (and `session/load`, `session/resume`):
a session that silently lacks the host's tools is worse than none. The error is `-32603`
with `data` = `{"kind": "mcp_unavailable", "server": "<name>"}` and a message such as
``MCP server `app` (http://127.0.0.1:4421/mcp): cannot connect``, `...: HTTP 401` or
``MCP server `app`: no answer in time while connecting (20 s)``. The servers that did
answer get the DELETE that ends their session.

**Opening and closing do not hold up the connection.** `session/new`, `session/load`,
`session/resume` and `session/close` run next to the read loop: while one waits for an MCP
server (or a close for its sandbox), prompts, cancels and permission answers of the other
sessions are handled. Messages of one session keep their order: what arrives for a session
that is still being loaded is held until its answer is sent (at most 256 messages; more is
answered with an error), and what arrives for a session that is closing is answered as an
unknown session.

**During the session**, per call:

| Situation | What happens |
| :--- | :--- |
| The server forgot the session (it restarted, the session expired): HTTP 404, or HTTP 400 whose body mentions the session (as the TypeScript SDK's example server answers) | A new session is opened (`initialize`, `notifications/initialized`) and the call is sent once more. The model notices nothing. Calls that find the session gone at the same time share one new session |
| Any other HTTP 400 | The server refused the call: the model gets `mcp_error`. The call is **not** sent again (a tool with a side effect would run twice) |
| The server is down, or dies during the call | The model gets the error `mcp_unavailable` (naming the server) and goes on; the session stays. Every request uses a new connection, so the next call reaches a server that is back |
| The server sends a request of its own on the answer's stream | `ping` is answered. Anything else (`sampling/createMessage`, `elicitation/create`, `roots/list`) gets the JSON-RPC error `-32601`, at once, so the tool does not wait for a timeout |
| Notifications on the answer's stream (`notifications/progress`, `notifications/message`, ...) | Read and dropped |
| `notifications/tools/list_changed` | Logged. The session keeps the tools it started with: a tool added later is not offered, one that was removed fails when called |
| `session/cancel` during a call | The call ends at once with a `cancelled` error result, the server gets `notifications/cancelled` with the `requestId` of the `tools/call`, the HTTP request is dropped. The turn ends as `cancelled` |
| No answer within `SANDCRAB_AGENT_MCP_CALL_TIMEOUT_SECS` (default 120) | The model gets `mcp_timeout`; the server gets `notifications/cancelled` |
| The tool reports a failure (`isError`) | The model gets `mcp_tool_error` with the tool's text |
| The server answers a JSON-RPC error | The model gets `mcp_error` with the code and message (the first 2 KiB of it) |

When the session closes (or the process ends in an orderly way), a server that gave a
session id gets an HTTP DELETE for it, so a host that keeps per-session state can drop it.

**Results** are text: text content and the text of embedded resources, joined by newlines,
cut at 64 KiB (the cut says how much is missing). An image, audio or a binary resource is
named (`[image content not shown (image/png)]`), not passed on. `structuredContent` is used
when there is no text content (the SDK sends both, the text being the same JSON). A
response body or a single event may be up to 8 MiB.

#### Tool names

Each session sends nine core tools plus `tool_search` and `tool_call`. Search by keyword or server to get full input schemas, then pass the chosen name and arguments to `tool_call`. An empty search lists the available servers and the built-in `processes` and `transfer` categories. Permission requests name the underlying tool.

| Tool | Arguments | Answer |
| :--- | :--- | :--- |
| `tool_search` | `query` (string, optional), `server` (string, optional: a `mcpServers` name or `processes` / `transfer`, any case), `limit` (integer 1..20, default 5; `null` counts as missing) | `tools`: the matching definitions with their full input schemas. No `query` and no `server`: `categories`, each server and category with its tool count. No match: a `hint` and the `categories`. Runs in the agent, never asks for approval, never starts a sandbox |
| `tool_call` | `name` (string, a name `tool_search` returned), `arguments` (object; missing or `null` is `{}`, a JSON string holding an object is taken as that object) | What the tool returns. The call is checked before any approval or sandbox start |

Errors of these two tools come back as `{"error": {"code": ...}}`:

| Code | When |
| :--- | :--- |
| `unknown_tool` | `tool_call` names no tool of the catalog; `suggestions` lists up to 3 close names |
| `use_direct_tool` | `tool_call` names one of the nine core tools: call it directly |
| `invalid_arguments` | `limit` of `tool_search` outside 1..20, or `tool_call` arguments that fail the local check: `message` is the reason with its path (`$.items[0]: ...`), `input_schema` the tool's schema |

A discovered MCP tool is named `mcp__<server>__<tool>`: `<server>` is the `name` of the
`mcpServers` entry, `<tool>` the name its server lists. Model APIs take `[a-zA-Z0-9_-]`
and at most 64 characters (the OpenAI function name rule, which Anthropic takes too), MCP
allows more, so both parts are reduced:

- Every other character becomes `_`; runs of `_` become one, and `_` at either end is
  dropped (so `__` only ever separates the parts). `send.message` → `send_message`,
  `files/read all` → `files_read_all`.
- A tool whose name was changed and is then the same as another tool's keeps apart by `_`
  and 8 hex digits of the SHA-256 of its real name: with `send_message` and `send.message`
  on one server, the first is `mcp__app__send_message` and the second
  `mcp__app__send_message_<8 hex>`. A name that needed no change always keeps it.
- A name too long for 64 characters is cut and marked the same way. A server name longer
  than 24 characters is cut to 15 and marked.
- A name does not depend on the order of the list or on the session's other tools, so it is
  the same in every session. Two servers of one session with the same reduced name are
  refused. At most 128 tools per server are taken.

Built-in tools never start with `mcp__`, so an MCP tool cannot take the place of one.

#### Tool schemas

A tool's `inputSchema` goes to the provider as it is (to Anthropic as `input_schema`, to
Chat Completions and Responses as `parameters`, never in strict mode), with the changes
without which a provider refuses the whole request:

- The top level is always `"type": "object"` with a `properties` object. A schema of another
  type becomes an object without constraints, and the original is quoted in the description.
- `anyOf`, `oneOf`, `allOf`, `not` and `enum` at the top level are removed, with `required`
  and `additionalProperties`; the properties of the variants are offered, none required, and
  the removed part is quoted in the tool's description (`The input must also satisfy: ...`).
- `$schema` is removed.

Everything below the top level is untouched. A provider that is stricter than that about
nested keywords can still refuse a tool.

**Input check.** `tool_call` checks the arguments against the tool's schema in the agent
before the call goes anywhere, so the model gets `invalid_arguments` with the schema at
once. The check knows `type`, `required`, `properties`, `additionalProperties`, `items`,
`enum`, `const`, `minimum`, `maximum`, `exclusiveMinimum`, `exclusiveMaximum`, `minLength`,
`maxLength`, `minItems`, `maxItems`, `anyOf`, `oneOf`, `allOf`, `not` and `$ref` to a
pointer in the same schema (`#`, `#/$defs/...`, `#/properties/...`, any `#/...`), nested
at most 16 deep. It never refuses what it does not understand: a `$ref` it cannot resolve
there (another document, a missing target) and any other keyword (`pattern`, `format`,
`uniqueItems`, ...) are not checked, and with `patternProperties` the keys outside
`properties` are not held to `additionalProperties`. The MCP server still validates every
call; the local check only catches a mistake sooner.

**Limits.** Tool definitions reach the model in `tool_search` results (which hold full
schemas), not in every request; what a server can put there is still bounded. Every cut is
marked in the tool's description.

| What | Limit | Past it |
| :--- | :--- | :--- |
| Tools of one server | 128 | The rest is not offered (logged) |
| MCP tools of one session, all servers | 256 | The rest is not offered (logged) |
| A tool's name, as the server lists it | 128 characters, no control characters | The tool is not offered (logged): the name is shown unchanged in approval dialogs |
| A description | 4 KiB | Cut, `[truncated ...]` |
| One `inputSchema` | 16 KiB of JSON | Replaced by an object without constraints; the description says `[input schema left out ...]` |
| Descriptions and schemas of a session together | 256 KiB | Later tools keep 256 bytes of description and get no schema |
| A JSON-RPC error message | 2 KiB | Cut, `[truncated ...]` |
| A result's text | 64 KiB | Cut (see above) |

#### What a host sees of its own tools

A host that gives the session its own MCP server recognises its tools in the updates and
answers their permission requests itself. The names it needs are the ones it chose, not the
model's: `_meta.sandcrab.mcpServer` is the `name` of its `mcpServers` entry and
`_meta.sandcrab.mcpTool` the tool's name as its server lists it, both unchanged.
`_meta.sandcrab.toolName` is the name the model used.

With `{"type": "http", "name": "my app", "url": ..., "headers": [...]}` and a tool
`send.message`, a call in `ask` mode produces, in this order:

```json
{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"<id>","update":{
  "sessionUpdate":"tool_call","toolCallId":"toolu_01","status":"pending",
  "title":"my app: send.message","kind":"other","rawInput":{"to":"ada"},
  "_meta":{"sandcrab":{"toolName":"mcp__my_app__send_message","mcpServer":"my app","mcpTool":"send.message"}}}}}

{"jsonrpc":"2.0","id":7,"method":"session/request_permission","params":{"sessionId":"<id>",
  "toolCall":{"toolCallId":"toolu_01","title":"my app: send.message","kind":"other","rawInput":{"to":"ada"},
    "_meta":{"sandcrab":{"toolName":"mcp__my_app__send_message","mcpServer":"my app","mcpTool":"send.message"}}},
  "options":[{"optionId":"allow_once","name":"Allow","kind":"allow_once"},
    {"optionId":"allow_always","name":"Always allow every call of my app: send.message in this session","kind":"allow_always"},
    {"optionId":"reject_once","name":"Reject","kind":"reject_once"}]}}
```

The host answers `{"jsonrpc":"2.0","id":7,"result":{"outcome":{"outcome":"selected","optionId":"allow_once"}}}`
(`allow_always` stops the questions for that tool for the rest of the session: every later
call of it, whatever its input, which for `bash` means every command; the option's text
says so, and names an MCP tool as its server does, not as the model does), the agent
sends `tool_call_update` with `in_progress`, calls the tool, and ends with

```json
{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"<id>","update":{
  "sessionUpdate":"tool_call_update","toolCallId":"toolu_01","status":"completed",
  "content":[{"type":"content","content":{"type":"text","text":"sent to ada"}}],
  "rawOutput":{"content":"sent to ada"}}}}
```

A failed call has `status` `failed`, the text `<code>: <message>` and
`rawOutput` = `{"error": {"code", "message"}}`. In `auto` mode there is no request and the
`tool_call` starts as `in_progress`. `_meta` is on the `tool_call` update and in the
permission request, not on later `tool_call_update`s: match those by `toolCallId`. In a
replayed conversation (`session/load`) a call of a tool that the session no longer has
carries the two parts of the model's name instead.

#### Not supported

stdio and legacy SSE servers; serving the server's own requests (sampling, elicitation,
roots); the listening GET stream, so a changed tool list is only noticed when its
notification arrives on an answer's stream, and is not applied; resuming a broken event
stream (`Last-Event-ID`): a stream that ends without the answer fails the call
(`mcp_protocol_error`), also when the server closed it to be polled; prompts and resources;
images in results; OAuth.

### What is and is not implemented

| Method | State |
| :--- | :--- |
| `initialize` | Yes. Protocol version 1; no `authMethods` (the key comes from the environment) |
| `session/new`, `session/resume`, `session/load`, `session/close` | Yes |
| `session/set_mode`, `session/set_config_option` | Yes (`mode`, `model`) |
| `session/prompt`, `session/cancel`, `$/cancel_request` (for a prompt) | Yes |
| `session/request_permission` (agent → client) | Yes |
| `session/list`, `session/fork`, `session/delete` | No |
| `authenticate` | No |
| `fs/*`, `terminal/*` (agent → client) | Not used: files and commands live in the sandbox |
| Image and audio prompts, `plan` updates | No |

Unknown methods get `-32601`, malformed lines `-32700`, anything before `initialize`
`-32600`, an unknown session `-32002`; unknown notifications are ignored.

### Stopping the process, and what a kill leaves

A sandbox is destroyed by the process that started it, and when that process is killed, by
the watcher it left behind.

| The host does | What happens |
| :--- | :--- |
| `session/close` | That session's sandbox is destroyed |
| Closes stdin | Running turns are cancelled, every sandbox is destroyed, exit code 0. At the latest 8 s after the end of stdin; a process that had to give up by then exits with code 1 and a warning on stderr |
| SIGTERM, SIGINT, SIGHUP or SIGQUIT | The same, exit code 128 + signal, at the latest 8 s after the signal. Also after stdin was closed |
| `session/cancel` | The turn ends with `cancelled`. A running `bash` is stopped in the sandbox (SIGTERM, 500 ms, SIGKILL to its process tree), a pending permission request is no longer waited for (its call is not run), an MCP call is no longer waited for and its server is sent `notifications/cancelled`. The sandbox and the session stay |
| SIGKILL (also of the whole process group) | The process destroys nothing. A libkrun microVM ends with it (stdin lifeline of its helper). A Docker container is removed by the orphan watcher, about a second later |
| SIGKILL, then SIGTERM (or SIGHUP, SIGINT, SIGQUIT) to every process of the user | The same: the watcher ignores these signals, removes the container and exits, at the latest 30 s after the agent is gone |
| The machine loses power, or every process of the user or cgroup gets SIGKILL | A Docker container stays until the next `crab acp` on the same state root starts |

**Every way out is bounded: 8 seconds.** The bound holds in every state: a backend that does
not answer, a signal that arrives after stdin has ended, and a host that stopped reading
stdout (the last messages are then dropped: the agent waits 2 s for them to be read). A
host can therefore close stdin, or send SIGTERM, wait 8 s and know the process is gone,
without ever needing SIGKILL. Within the bound: sessions get 5 s together to end their
turns and destroy their sandboxes, and whatever is left is destroyed again from the process
itself.

On a signal the sandboxes are destroyed at once, all at the same time, and without a grace
period inside the container (the session's directories are host directories; nothing is
lost). On Linux the process then exits about a second after SIGTERM (1.0 to 1.6 s measured
with one Docker session).

**The outgoing queue is bounded.** At most 1024 messages wait for the client to read them.
When it is full, the agent stops reading stdin and the sessions' updates wait (streamed text
is merged meanwhile), so a client that does not read slows the agent down instead of growing
its memory. Signals are still handled, within the bound above.

**A killed process does not leave its Docker sandbox running.** Before its first sandbox, a
`crab acp` on the Docker backend starts one small process of its own: the same binary,
as `crab reap-on-exit`, in a session of its own (`setsid`), holding the read end of a
pipe whose other end only the agent holds. When the agent is gone, however it went, the
pipe ends, and the watcher removes the containers that carry the agent's pid and start time
in their owner labels, then exits. A host sees it as a second `crab` process per agent
that outlives the agent by about a second, and never by more than 30 seconds.

The contract for a host that cleans up after an agent it killed: **a per-user SIGTERM sweep
does not stop the cleanup; a per-user SIGKILL sweep does, and then the next start removes
the container.**

- It is one per agent process, not per session; it sleeps in a read and holds no key, no
  session and no Docker connection until it has work. It is started with a cleared
  environment: `PATH`, `HOME`, `TMPDIR`, `XDG_RUNTIME_DIR`, the `DOCKER_*` variables and
  `SANDCRAB_DOCKER_TRANSPORT`, nothing else.
- Being in its own session, it survives a kill of the agent's process group.
- It ignores SIGTERM, SIGHUP, SIGINT and SIGQUIT for its whole life, from before the agent
  starts its first sandbox. It has one job and ends by itself, so there is nothing these
  signals could ask of it, and a host that sends SIGTERM to every process the user has
  left, right after killing the agent, would otherwise stop it in the middle of that job.
- Its life after the agent is bounded: **30 seconds**, as a hard deadline for the whole
  process and not per try, also when Docker does not answer. Within it, it retries every
  5 s. A host never has to kill it; one that waits for the user's processes to be gone
  waits at most that long.
- It holds nothing of the agent's that a host could be waiting for: it is not in the
  agent's process group or session, its working directory is `/`, and it has none of the
  agent's stdin, stdout or stderr.
- It does not survive SIGKILL: a SIGKILL to every process of the user or of the cgroup (a
  systemd unit stopped with `KillMode=control-group` once its stop timeout is over, the
  container the agent runs in being torn down) ends it like any process. The same holds
  when Docker does not answer within the 30 s. Then the sweep below is what is left.
- If it cannot be started, a warning on stderr says so, once, and the agent runs.
- Its stdout and stderr are not the agent's: a host that waits for the end of the agent's
  pipes does not wait for the watcher.

**What even that leaves is removed by the next start.** As `crab acp` starts on
the Docker backend, and before it starts a sandbox of its own, it removes the Sandcrab
containers whose owner is gone. Every container carries labels with the uid, the pid, the
start time and the boot id of the process that started it and with its state directory,
and the sweep is the one `sandcrab server` and `sandcrab doctor --fix` use. A container is
removed only when all of this holds:

- it is a Sandcrab Docker container (`sandcrab.managed=true`),
- it was started by the same user, on the same state root (`SANDCRAB_HOME`),
- the process that started it is dead (or a zombie), or belongs to an earlier boot.

Sandboxes of processes that are alive are not touched: other `crab acp` processes,
`sandcrab server`, a CLI session. The sweep is logged on stderr when it removed something,
does not delay `initialize`, and the first `session/new` waits for it (at most 30 seconds).

Limits of the sweep:

- It runs when a `crab acp` starts **on the same state root as the same user**, and
  from `sandcrab doctor --fix`. No timer runs it.
- On Linux the owner is recognised by its pid and its start time, so a pid that was given
  to another process does not keep an orphan alive. On macOS only the pid is known (and
  there is no boot id): an orphan whose owner's pid is in use again stays until that
  process is gone too. Containers started by an older `crab` carry no start time and
  are matched by pid alone.
- Firecracker and libkrun remove the leftovers of dead owners themselves when the backend is
  built, that is at the first `session/new`.

## Host-owned features

An embedding host that already provides some features tells the agent which ones, and the
agent leaves them to it ([design](design/host-mode.md)). The names are `isolation`,
`browser`, `skills`, `delegation`, `memory`, `knowledge`, `compaction`, `sessions`,
`approvals` and `mcp`. A name means different amounts in different front ends: the complete
matrix, with the four labels (unsupported, declared, suppressed, executed) for the CLI, ACP,
`serve` and the Rust API, is [ownership.md](ownership.md).

| Feature | What changes |
| --- | --- |
| `isolation` | The sandbox tools run in the agent process: only `acp --host-sandbox` sets it ([Host-sandbox mode](#host-sandbox-mode---host-sandbox)). The CLI refuses it at start, and `crab serve` ignores it |
| `browser` | The system prompt leaves out the template's headless-browser lines (image vision through `file_read` and `download` stays) |
| `compaction` | No automatic compaction, no compaction after a "context too long" answer, and `/compact` is refused ([Context window and compaction](#context-window-and-compaction)). `crab serve` ignores the name and runs native compaction |
| `sessions` | No journal is written; `--resume` and `--continue` are refused, and over ACP `loadSession` is `false`, `sessionCapabilities.resume` is absent and `session/load` / `session/resume` fail ([Sessions and resume](#sessions-and-resume)). `crab serve` ignores the name and always journals and resumes |
| `approvals` | ACP `ask` mode still sends permission requests, and the system prompt keeps its `# Approvals` section, so it does not change with `session/set_mode` |
| `skills` | No `SKILL.md` is looked for, nothing is mounted for skills and no skill block is added ([Skills](#skills)) |
| `memory`, `knowledge` | Suppressed when host-owned. A plugin adapter still runs when one is bound with a matching scope: in Rust always, in ACP only when the embedding host injects it and does not claim the name. The CLI and `serve` have no adapter, so there the name is only stored (CLI) or ignored (`serve`) |
| `delegation` | Stored and echoed (ACP); this version has no delegation feature to suppress |
| `mcp` | Stored and echoed (ACP); the host's `mcpServers` over ACP run whether or not it is claimed, and the CLI and `serve` have no MCP client |

Each optional extension (`memory`, `knowledge`) is selected independently when a session
is assembled: **disabled** (the default), a **plugin** adapter the agent was assembled
with, or **host-owned**. Host ownership suppresses any local hooks or tools for that
extension; a host that does not send the flag keeps its own caller tools and is not
granted ownership of the extension. Never infer consent: a missing flag is not ownership.
A disabled extension adds nothing: no prompt bytes, no tool schemas, no network calls. One
extension is provided once: a host-owned extension never also runs a plugin, and that
conflict is refused before a session starts. Host ownership of `memory` or `knowledge`
leaves the other extension independently configurable, and leaves host-owned `sessions`
and `compaction` independent.

No host-owned feature adds anything to the fixed prefix (system prompt and tool
definitions); a test of the context budget checks every one.

**At start.** `--host-owned <names>` (comma-separated), or `SANDCRAB_AGENT_HOST_OWNED`, on
the command line and on `crab acp`. The command line also takes a saved default:
`crab config set host-owned browser,sessions`, stored as the array `host_owned` in
`settings.json` and removed with `crab config unset host-owned`. A flag or a
variable replaces the saved list; `none`, alone, clears it for one run. `crab acp`
never reads `settings.json`.

`crab serve` accepts the same flag and variable (the argument is global), but it never reads
`host_owned` from either one or from `settings.json`: the serve path returns before the
host-owned merge ([session.rs](../crates/sandcrab-agent/src/session.rs)) and never calls the
start-up check. Nothing is suppressed there, `isolation` included, and its sessions always
journal and resume with native compaction.

A start is refused (exit 1, with the reason) when:

- `isolation` is named in `--host-owned`, `SANDCRAB_AGENT_HOST_OWNED` or `settings.json`
  (``isolation is set only by `acp --host-sandbox` ``). A saved one is refused at every CLI
  start and by `crab config`; `config unset host-owned` (or `config set host-owned` with
  valid names) repairs the file;
- `--host-sandbox` is given with `--host-owned none` (`--host-sandbox conflicts with
  --host-owned none`);
- `sessions` is host-owned and `--sessions-dir`, `--resume` or `--continue` is given;
- `compaction` is host-owned and `--compact-at` (or `SANDCRAB_AGENT_COMPACT_AT`) is set to a
  value above `0`. The default and an explicit `0` do not conflict;
- a name is unknown, or `none` is combined with another name.

These refusals are the CLI's and `crab acp`'s. `crab serve` runs none of these checks (see
above), so `crab --host-owned isolation serve` starts.

**Over ACP.** A client adds features once, at `initialize`, with an array of names in
`clientCapabilities._meta.sandcrab.hostOwned`. Absent or `null` adds none, like `[]`. The
answer always echoes the effective set (the start's features and the client's) in
`agentCapabilities._meta.sandcrab.hostOwned`; it holds for every session of the
connection. `initialize` fails with `-32602` when:

- `hostOwned` is not an array of strings, holds `none`, or holds an unknown name;
- it names `isolation` and the process was not started with `--host-sandbox`
  (`data.kind` = `host_mode_violation`);
- it names `sessions` and the process was started with `--sessions-dir`, or `compaction` and
  an explicit `--compact-at` (`data.kind` = `host_mode_conflict`).

Standard ACP capabilities (`fs`, `terminal`, `session.compaction`, `subagents`) are never
read as host ownership.

## How it works

- **Engine and front end.** The conversation lives in a session engine
  (`sandcrab_agent::engine`): one task per session owns the history and the sandbox. A
  front end sends it operations (`Prompt`, `Cancel`, `Reset`, `Compact`, `Close`) and reads an ordered
  stream of events (turn started, text and thinking deltas, tool call started and
  finished, usage, turn finished with its timing marks, errors). The REPL and `-p` are one
  consumer of that stream; the tests are another, with a fake model and a fake tool
  executor. The engine has no terminal code.
- **Session store.** The engine is the only writer of the session's journal. It tracks
  which messages the journal already holds and appends the difference as one record after
  every assistant message and every round of tool results, then closes the turn with a
  record before it reports the turn as finished. A request the API rejects as invalid
  (other than as too long) still rolls the turn back; the journal records that as a
  smaller `base`.
- **Start-up.** Mounts are checked first, so their errors are immediate. The sandbox is
  then spawned while the session starts: the prompt is ready and the first model request
  leaves without waiting for it, and only the first tool call waits. The banner is printed
  when the sandbox is up. One exception: with `--port` the system prompt names the host
  addresses, which exist only after the spawn, so the session waits for the sandbox.
- **Ctrl-C** cancels the turn, in the sandbox too. The model stream is dropped (nothing of
  that response is kept). A running `bash` command is stopped with every process it
  started (`SIGTERM`, 500 ms, `SIGKILL`), and its result is what it had printed, marked
  `"cancelled": true`. This works because the agent runs `bash` through `crabd`'s process
  API (`process.open`, `process.cancel`) with the `bash` tool's result format, not through
  the `bash` tool call, which cannot be cancelled. The engine waits up to 2 s for the
  sandbox to confirm; a call that has not returned by then is dropped (for `bash` that
  closes its connection, which stops the command as well) and answered as interrupted. A
  second Ctrl-C ends the wait at once. The file and search tools cannot be interrupted:
  they finish what they were doing (a `grep` or `glob` over a large tree walks on until
  its result limit), and their result is kept if it arrives within the wait.
- **Exit.** The sandbox is destroyed on every way out: `/exit`, Ctrl-D or end of input,
  the end of a `-p` run, and `SIGTERM` / `SIGHUP` / `SIGQUIT` (exit code `128 + signal`,
  within 8 s). The engine waits at most 4 s for a sandbox that is still starting and 4 s
  for the destroy, then reports what it could not finish; the last cleanup before the
  process exits waits up to 8 s more.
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

The same marks are in the `turn` record of the session's journal, in microseconds.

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
cargo test -p sandcrab-agent --test sessions                  # the session store: journal round trip, a journal cut by a crash, resume, mounts, instruction files
cargo test -p sandcrab-agent --test engine harness_overhead -- --nocapture   # harness overhead numbers, no model and no sandbox
cargo test -p sandcrab-agent --test acp                       # ACP mode: the built binary on pipes, a loopback model and MCP server, a scripted executor
cargo test -p sandcrab-agent --test acp -- --ignored          # ACP mode on a real Docker sandbox, and against the TypeScript SDK's MCP server (see below)
cargo test -p sandcrab-agent --test mcp_interop -- --ignored  # the MCP client against the TypeScript SDK's server: sessions or none, SSE or JSON
cargo test -p sandcrab-agent --test docker_e2e -- --ignored   # fake LLM against a real Docker sandbox
cargo test -p sandcrab-agent --test libkrun_e2e -- --ignored  # fake LLM in a libkrun microVM, host dir over virtio-fs
```

The MCP interop tests start `crates/sandcrab-agent/tests/fixtures/mcp-server/server.mjs`, a
server on the official `@modelcontextprotocol/sdk` (pinned by the lockfile next to it). They
need Node on `PATH` (run with Node 26) (or `SANDCRAB_TEST_NODE=/path/to/node`) and the fixture's
dependencies, installed once with `npm ci` in that directory; without either they print
`SKIPPED` with the reason and pass. They need no model, no key and no sandbox.
