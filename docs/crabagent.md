# crabagent

`crabagent` is a minimal coding agent: Claude (Anthropic Messages API) whose only tools are
Sandcrab's 16 tools, running inside one ephemeral sandbox per session, on persistent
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

# Pick up the last session of these mounts in a new sandbox (see "Sessions and resume")
crabagent --backend libkrun --rw ~/code/app --rw ~/code/lib --ro ~/code/design-system --continue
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
Quitting does not lose the conversation: `--continue` or `--resume <id>` picks it up again.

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
| `-t, --template <name>` | `ts-dev`; on a resume, the session's | Sandbox template |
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
| `--model <id>` | `claude-sonnet-5-5` | Also `CRABAGENT_MODEL` |
| `--effort low\|medium\|high\|xhigh\|max` | model default | `output_config.effort`. Also `CRABAGENT_EFFORT` |
| `--max-tokens <n>` | `64000` | Per model response |
| `--max-turns <n>` | `100` | Model calls per user turn |
| `--no-fallback` | off | Do not send the server-side refusal fallback |
| `--resume <id>` | none | Continue the stored session `<id>` in a new sandbox with its mounts |
| `--continue` | off | Continue the most recent session with the mounts given, or, with none given, the one started from the current directory |
| `--override-mounts` | off | With `--resume` / `--continue`: accept mounts that differ from the stored ones |
| `-p, --prompt <task>` | REPL | One task; `-` reads it from stdin |
| `--keep-alive <secs>` | `0` | Requires `-p`; see above |
| `--env-file <path>` | first `.env` from cwd up to the repo root | Where `ANTHROPIC_API_KEY` is read |
| `--timings` | off | Print timing marks: start-up, sandbox spawn, and per turn the time to first token, each tool round trip and the harness overhead of every step |
| `-v` / `-vv` | off | Debug logs to stderr |

`crabagent sessions` lists the stored sessions (it takes `--state-dir`).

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

## Sessions and resume

Every session is saved to a journal, `<state root>/agent/sessions/<session id>.jsonl`
(directory `0700`, files `0600`). The banner and the last line of a run print the id.

```sh
crabagent sessions                                  # id, last activity, turns, template, directory, mounts
crabagent --backend libkrun --continue              # the most recent session started from this directory
crabagent --backend libkrun --rw ~/code/app --continue   # ... or the most recent one with these mounts
crabagent --backend libkrun --resume 20261202-101500-ab12cd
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
- One process per session: a journal that another `crabagent` has open is refused.
- `/reset` forgets the conversation in the journal too (a later resume starts empty).

### What the journal holds

One JSON object per line, each with a wall-clock `ts` (RFC 3339, UTC):

| Record | Written | Contents |
| --- | --- | --- |
| `session` | first line | `v` (format version, 1), `id`, `model`, `system` (the system prompt), `spec`: `dir` (where the command was run), `template`, `backend`, `network`, `cwd`, `ports`, `mounts` (`kind` `primary` / `workspace` / `host`, `workspace` or `host`, `guest`, `read_only`) |
| `turn` | once per user turn, when it ends | `turn`, `started`, `model`, `base`, `messages`, `outcome`, `in_flight` (a cancelled turn), `usage` (this turn), `totals` (the session, per model), `timings` (the marks of `--timings`, in microseconds) |
| `reset` | `/reset` | |
| `spec` | a resume with another spec (`--override-mounts`, another template or directory) | the new `spec` |
| `end` | the session closes | `turns`, `totals` |

`messages` are the exact API messages. `base` says how many messages of the history before
the record stay: a plain turn appends (`base` is the previous length), a turn that changed
earlier messages (old images replaced by placeholders, an image the API rejected, a rejected
turn rolled back) has a smaller `base` and carries everything after it again. Replaying is
"keep `base` messages, then append `messages`", record by record.

The journal is written at the end of each turn, in one write followed by `fdatasync`. A
crash in the middle of a turn loses that turn and nothing before it. A record cut short by a
crash is dropped when the journal is loaded, and removed on the next resume. The file of a
new session appears with its first finished turn.

Journals contain everything the model saw and wrote, image bytes and file contents included:
treat them as sensitive and scan before sharing. The older `--transcript` log is gone: the
journal replaces it (per-request records and response ids are no longer written; the
messages, usage and timing marks are).

## Project instruction files

When a session starts, crabagent reads `AGENTS.md` and `CLAUDE.md` from the root of every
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
- **Only files inside the mount.** A regular file, or a link that resolves inside the
  mounted directory (`CLAUDE.md` linked to `AGENTS.md` is loaded once). A link that leaves
  the directory is not followed. `@file` imports inside these files are not expanded.
- **Placement.** The files go into the first user message of the conversation, never the
  system prompt, which stays the same bytes for the whole session, so the cached prefix
  does not move. (A resume builds the system prompt again from the same facts; with
  `--port` the host addresses in it are new.) The files are a snapshot: a resume replays the
  stored message, and the files as they are now are used only for a conversation that
  starts in that run (after `/reset`).
- Workspaces mounted by name (`-w`, `--mount`) are not searched.

## ACP mode

`crabagent acp` is the same agent behind the [Agent Client Protocol](https://agentclientprotocol.com)
(version 1): a host program (an editor, an orchestrator) starts the process and speaks
newline-delimited JSON-RPC 2.0 on its stdin and stdout. Stdout carries protocol messages
only; logs go to stderr. One process serves one client and any number of sessions; each
session has its own sandbox, created when the session is opened and destroyed when it is
closed, when stdin ends, or on SIGTERM / SIGINT / SIGHUP (exit code 128 + signal).

### Launching it

```sh
crabagent --backend docker --template base acp
```

The backend is explicit, by `--backend` or `SANDCRAB_BACKEND`: without one the process
exits with an error before it reads a message. It never picks one. Docker and libkrun can
mount a session's directories; Firecracker cannot (block volumes only), and `session/new`
says so.

Everything can come from the environment, so a host that passes an exact environment and no
secret on the command line needs only `crabagent acp`:

| Variable | Meaning |
| :--- | :--- |
| `ANTHROPIC_API_KEY` | Required to open a session. Read from the environment only: ACP mode looks for no `.env` file |
| `ANTHROPIC_BASE_URL` | Another API endpoint (a proxy, a test double) |
| `SANDCRAB_BACKEND` | `docker` or `libkrun` |
| `SANDCRAB_HOME` | State root (template pins, artifacts, journals). Default `~/.sandcrab` |
| `CRABAGENT_SESSIONS_DIR` | Where session journals go, when they should not live under the state root (a per-run directory, say). Default `<state root>/agent/sessions` |
| `CRABAGENT_MODEL` | The model a new session starts with |
| `CRABAGENT_EFFORT` | Effort, as for the CLI |
| `CRABAGENT_ACP_MODE` | The mode a session starts in: `ask` (default) or `auto` |
| `CRABAGENT_PERMISSION_TIMEOUT_SECS` | How long the client has to answer a permission request (default 600) |
| `SANDCRAB_CRABD` | Host path of the static `crabd` |
| `RUST_LOG` | Log filter for stderr |

`--template`, `--templates-dir`, `--network`, `--env`, `--max-turns`, `--max-tokens` and
`--crabd` go before `acp` and mean what they mean for the CLI. The workspace, mount, port,
prompt and resume flags are not used: sessions say what they need.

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
from them. One process at a time holds a session: a second one is refused.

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
every MCP tool. The request names a call that was already announced (`tool_call`, status
`pending`) and repeats its title, kind, locations, diff and raw input. The options are
`allow_once`, `allow_always` (that tool, for the rest of the session) and `reject_once`.
A rejection, a `cancelled` outcome, an error answer or no answer within the time limit
all mean the call is not run: the model gets a `permission_denied` error result and the turn
goes on. An allowed call moves to `in_progress`.

Permissions decide what runs; the sandbox decides what a run can reach. `auto` inside a
sandbox with one read-write directory is still confined to that directory.

### Config options

`session/set_config_option` with `configId` `model` switches the model from the next
request on and answers with all `configOptions`, the new `currentValue` among them. Any
well-formed model id is accepted (the list offered is a suggestion; the provider decides).
`configId` `mode` is the same as `session/set_mode`.

### What a prompt produces

| Update | When |
| :--- | :--- |
| `agent_message_chunk`, `agent_thought_chunk` | Text and thinking as they stream, with a `messageId` per block |
| `tool_call` | A call starts: `toolCallId`, `title`, `kind`, `status`, `locations`, `rawInput`, for edits a `diff` in `content`, the tool's name in `_meta.sandcrab.toolName` |
| `tool_call_update` | `in_progress` after an approval; `completed` or `failed` with the output as text `content` and as `rawOutput` |
| `usage_update` | After every model request: `used` (tokens in context), `size` (the window), `cost` |
| `current_mode_update` | After `session/set_mode` |

Kinds: `execute` (`bash`, `process_*`), `read` (`file_read`, `list_dir`, `download`), `edit`
(`file_write`, `file_edit`, `upload`), `delete`, `move`, `search` (`glob`, `grep`), `other`
(MCP tools). An edit's diff is the replaced fragment (`oldText` → `newText`), not the whole
file; a new file has `oldText: null`. Long values are cut. Every call that starts ends
exactly once, also when its turn is cancelled (`failed`).

`cost.amount` (USD) is the cost of the **whole session**, earlier runs of a resumed session
included; `_meta.sandcrab.runCostUsd` is the cost since this process started. A model
without a known price gets no `cost`.

The `session/prompt` answer carries `stopReason` and the turn's token `usage`:

| Turn ends | Answer |
| :--- | :--- |
| The model finished | `end_turn` |
| `--max-turns` model requests used up | `max_turn_requests` |
| The model refused | `refusal` |
| `session/cancel` | `cancelled` |
| The API rejects the key | JSON-RPC error `-32000` (authentication required) |
| Another model failure, or the sandbox is lost | JSON-RPC error `-32603`, `data.kind` = `model_error` / `sandbox_lost` |

A prompt is text, embedded text resources and resource links. One prompt runs per session
at a time; a second one is refused with `-32600`.

### MCP servers

`mcpServers` entries of type `http` (streamable HTTP) are connected when the session opens:
`initialize`, then `tools/list`. Their tools are offered to the model as
`mcp__<server>__<tool>` next to the sandbox tools, and run from the agent process, not from
the sandbox (a sandbox without network still reaches them). A server that cannot be reached
or refuses the credentials fails `session/new`. Results are text, cut at 64 KiB; images and
other content are named, not passed on.

The configured headers (a bearer token) are sent to that server and nowhere else: they are
in no log line, error, update or journal, redirects are not followed, and a result that
quotes a header value is scrubbed before the model or the client sees it.

Not supported: stdio and legacy SSE servers (refused by name with `-32602`), server-initiated
requests (sampling, elicitation, roots), the listening stream and so `tools/list_changed`,
resuming a broken event stream, re-initializing after the server forgets the session (HTTP
404), OAuth.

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
| Image and audio prompts, `plan` and `available_commands_update` updates | No |

Unknown methods get `-32601`, malformed lines `-32700`, anything before `initialize`
`-32600`, an unknown session `-32002`; unknown notifications are ignored.

Known limit: the sandbox is destroyed by this process. If it is killed with SIGKILL, a
libkrun microVM ends with it (stdin lifeline), a Docker container does not and has to be
removed by the operator (`sandcrab` lists it). Give the process a moment after SIGTERM.

## How it works

- **Engine and front end.** The conversation lives in a session engine
  (`sandcrab_agent::engine`): one task per session owns the history and the sandbox. A
  front end sends it operations (`Prompt`, `Cancel`, `Reset`, `Close`) and reads an ordered
  stream of events (turn started, text and thinking deltas, tool call started and
  finished, usage, turn finished with its timing marks, errors). The REPL and `-p` are one
  consumer of that stream; the tests are another, with a fake model and a fake tool
  executor. The engine has no terminal code.
- **Session store.** The engine is the only writer of the session's journal. It tracks
  which messages the journal already holds and, when a turn ends, writes the difference as
  one record before it reports the turn as finished. Nothing is written during a turn: the
  history is then not a state a session could resume from (a tool call waits for its
  result, a rejected request may still be rolled back).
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
cargo test -p sandcrab-agent --test acp -- --ignored          # ACP mode on a real Docker sandbox
cargo test -p sandcrab-agent --test docker_e2e -- --ignored   # fake LLM against a real Docker sandbox
cargo test -p sandcrab-agent --test libkrun_e2e -- --ignored  # fake LLM in a libkrun microVM, host dir over virtio-fs
```
