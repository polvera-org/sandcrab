# Changelog

All notable changes to Sandcrab. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).

## [0.5.7] - 2026-12-29

### Backends
- On a Mac, `sandcrab libkrun install` downloads the pinned libkrun 1.19.8 and libkrunfw 5.6.4 itself, so it works
  although Homebrew has moved to newer versions. It needs `brew install molten-vk libepoxy` and no longer
  `brew install libkrun libkrunfw`. Libraries that 0.5.6 and earlier installed go on working.

### CLI
- `sandcrab` uses the `crabd` next to its own binary (links resolved), as `crab` does, so an installed release no
  longer needs `SANDCRAB_CRABD`. `--crabd` and `SANDCRAB_CRABD` still come first.

## [0.5.6] - 2026-12-27

### Security
- Docker: nothing a program writes in `/run/sandcrab` stays on the host after its sandbox is destroyed. With the `tcp`
  transport the folder is read-only inside, and the host deletes the auth token before the sandbox is handed out. With
  the `unix` transport, destroy also removes folders a program locked or nested very deep. `sandcrab server` gets the
  settings `[limits] max_vcpu` (8) and `max_memory_mb` (16384), which also hold for what a template asks for.
  **Breaking:** two kinds of create that worked before now fail. With the `unix` transport (the default on Linux), a
  server or SDK program that is neither root nor the sandbox's user is refused, also when they share a group: set
  `SANDCRAB_DOCKER_TRANSPORT=tcp` for it. And `sandcrab server` refuses a template that itself asks for more than 8 CPUs
  or 16384 MB, in its self-test too: raise the two settings for it.

## [0.5.5] - 2026-12-26

### crab (formerly sandcrab-agent)
- A host that embeds the agent can send a user message into a running turn, with `EngineHandle::steer`. The model gets
  it after the results of the running tool calls, or in one more step if it had just given its last answer. The call
  answers `Taken` or `NotTaken`, so the host knows whether it still has the message to send.

### SDK
- `sandcrab_sdk::server_client` is a Rust client of `sandcrab server`: create, list and destroy sandboxes, and run a
  process with its stdin and output as byte streams. `ssh` and `rsync` reach a sandbox through such a process, with
  no port ([docs/server.md](docs/server.md#ssh-into-a-sandbox)). The `general` template gains `openssh-server` and
  `rsync` and grows by about 5 MB: to get them, build and pin it again (`templates/build.sh general`), and for
  vercel push it again (`templates/push-vercel.sh general`).

### Docs
- The recipe for SSH into a sandbox ([docs/server.md](docs/server.md#ssh-into-a-sandbox)) says how to quote a `SetEnv`
  value, that a sandbox running as root gets no login, and which user to name on vercel.

## [0.5.4] - 2026-12-24

### crab (formerly sandcrab-agent)
- A host that embeds the agent sets how many model requests one prompt may make, with `AgentBuilder::max_turns`.
  Before, only the command line could (`--max-turns`), and an embedded agent always stopped after 100.

## [0.5.3] - 2026-12-23

### Backends
- Docker: a folder on a removable drive (`/run/media/<user>/<drive>/<folder>`) can be the guest path of a host mount.
  Everything else below `/run` is still refused, the drive itself too (#157).

### Fixed
- Docker: the first cleanup after a kill removes a sandbox whose network guard was still there. Before, it removed only
  the guard and its relay, and failed on macOS because the socket volume was in use; the next cleanup removed the rest
  (#156).

### Other
- New template `general`: one image that covers most agent work without root. It is `ts-dev` plus a C toolchain,
  `pip`, `uv`, Chromium with Playwright and `agent-browser`, `ffmpeg`, `sqlite3`, `ssh`, `wget`, `zip`, `tree`, `vim`
  and `nano`. A plain `pip install` works and installs into `$HOME/.local`, which is on `PATH`. It is 1 GB compressed
  on amd64 (`ts-dev`: 291 MB). Build it with `templates/build.sh base ts-dev general`; `templates/build.sh` without
  names now builds it too (#152).
- New crate `sandcrab-workflow`: a workflow engine that needs no sandbox and no agent. A workflow is a YAML file of
  steps with dependencies; the engine runs each step when its dependencies are done, retries, cancels a run or one
  step and waits until the work has really stopped, and after a restart of the host runs the unfinished steps again.
  Step types are the host's (the engine ships `condition`), and runs are kept through a trait with a SQLite store and
  one in memory. Started by hand in this release. Guide and a worked example: `docs/workflows.md` (#158).

## [0.5.2] - 2026-12-21

### crab (formerly sandcrab-agent)
- The agent is an embeddable SDK now: `AgentBuilder` opens a session over six replaceable ports
  (`context`, `store`, `skills`, `engine`, `memory`, `knowledge`), picks execution with `sandbox(spawner)`,
  `executor_factory(...)` or `without_tools()`, and takes the model and executor of your choice. The file
  journal stays the default and an in-memory store can resume through the same assembly, an external engine
  drives a turn through the same validated tool and event path, and a host can own memory or the `knowledge`
  extension independently (both stay disabled unless a host or plugin binds them). A host can also take
  ownership of features it already has (sessions, skills, compaction, approvals, MCP): an ownership flag is a
  suppression decision, never an automatic callback. The optional memory and knowledge tools give scoped reads
  on demand. The docs now present Sandcrab as an open-source Rust SDK for building agents and running their
  tools: new embedding, ownership, session and execution guides, a rewritten README, docs hub, walkthrough,
  presentation and landing, and corrected benchmark evidence with accessibility fixes (#151).

### SDK
- A host folder can be mounted at `/tmp` with an explicit `guest_path`, so that `/tmp` can outlive a sandbox. On the
  Docker backend the mount replaces the `/tmp` tmpfs, and `tmp_exec` and `tmp_size_mb` with it. libkrun still
  refuses it (#154).

### Other
- New template `general`: one image that covers most agent work without root. It is `ts-dev` plus a C toolchain,
  `pip`, `uv`, Chromium with Playwright and `agent-browser`, `ffmpeg`, `sqlite3`, `ssh`, `wget`, `zip`, `tree`, `vim`
  and `nano`. A plain `pip install` works and installs into `$HOME/.local`, which is on `PATH`. It is 1 GB compressed
  on amd64 (`ts-dev`: 291 MB). Build it with `templates/build.sh base ts-dev general`; `templates/build.sh` without
  names now builds it too (#152).

## [0.5.1] - 2026-12-17

### crab (formerly sandcrab-agent)
- On `opencode-go` the session's context window is the one Go's model list gives the model (about 1M tokens for
  most models, 500k for `grok-4.7`), not the 128k family figure for `kimi*` and `deepseek*`, so Go sessions no longer
  compact far too early. The live list is read once per process in the background (short timeout, never blocking or
  failing a session); until then, or when it cannot be read, the built-in list, which carries the same windows,
  answers. `--context-window` still wins, and other providers are unchanged (#141).

## [0.5.0] - 2026-12-17

The coding agent is now `crab`. It gains two subscription providers: `opencode-go` for an OpenCode Go plan, and
`chatgpt` for a ChatGPT plan through OpenAI's own Sign in with ChatGPT, which replaces `--provider codex`.

### Upgrade notes
- Run `crab` instead of `sandcrab-agent`. `sandcrab-agent` stays an alias binary through 0.5.x; the `crabagent`
  binary is removed, and `CRABAGENT_*` variables are no longer read (use their `SANDCRAB_AGENT_*` names).
- `--provider opencode` is now `--provider opencode-go`. The old name still works with a notice, and it needs an
  OpenCode Go subscription; for the pay-as-you-go Console, use `--provider openai-compatible --base-url`.
- `--provider codex` is removed. Sign in once with `crab login chatgpt` and use `--provider chatgpt`.
- Release archives: the static musl build ships as `crab-<version>-<arch>-unknown-linux-musl.tar.gz` and, during
  0.5.x, `sandcrab-agent-<version>-<arch>-unknown-linux-musl.tar.gz`. No `crabagent-*` archive is built any more.

### Breaking changes (upgrade notes)
- The coding agent is now `crab`. `sandcrab-agent` still works as an alias binary during 0.5.x (`--version` and
  `--help` say the name it was started by, and one line on stderr names `crab`); the `crabagent` binary is gone.
  Variables keep their `SANDCRAB_AGENT_*` names; `CRABAGENT_*` variables are no longer read, and one line on stderr
  names each one set, with the `SANDCRAB_AGENT_*` name to use. ACP `agentInfo.name`, the user agent and the stderr
  prefix say `crab`; the `serve` model alias is `crab` (`sandcrab-agent` still accepted). Saved keys, settings and
  sessions under `<state root>/agent/` keep working. Release archives: the static musl build ships as `crab-*` (with a
  `sandcrab-agent` link) and `sandcrab-agent-*`, the full archive holds `crab` with a `sandcrab-agent` link, and
  `scripts/package-sandcrab-agent-musl.sh` is now `scripts/package-crab-musl.sh` (the old name forwards to it). No
  `crabagent-*` archives are built any more: a downstream host that pins `crabagent-*` (Polvo) must move to `crab-*`
  (#140).
- The `opencode` provider (OpenCode Console, pay as you go) is replaced by `opencode-go` (OpenCode Go, Chat Completions
  at `https://opencode.ai/inference/go/openai/v1`). `OPENCODE_API_KEY` is still the key and alone still picks the
  provider, and the default model is `kimi-k3.1-pro`, so `OPENCODE_API_KEY=... crab` works without `--model`. Every
  request carries an `x-opencode-session` header, stable for a session and new for the next. `--provider opencode`, a
  saved default, a saved key and a stored session journal under the old name are read as `opencode-go` with one line on
  stderr, and the files are rewritten under the new name on the next save; the Console is no longer a preset
  (`--provider openai-compatible --base-url https://opencode.ai/inference/openai/v1`). A 403 `EntitlementError` says the
  key's workspace has no OpenCode Go subscription. `/login` lists "OpenCode Go". `/model` lists the models of `GET
  /inference/go/v1/models` with context and prices (read on demand, kept for the process, the built-in list with one
  line when it cannot be read), and `/usage` and `crab usage` print the rolling, weekly and monthly meters of the plan
  (the other providers answer "not available") (#141).
- `crab` signs in with ChatGPT: `crab login chatgpt` (or `/login chatgpt`) opens the browser on OpenAI's sign-in
  page, takes the answer on a one-time listener on 127.0.0.1 (5 minutes, the address is always printed too,
  `--no-browser` for SSH), and saves crab's own tokens in `<state root>/agent/chatgpt.json` (mode 0600). Provider
  `chatgpt` then runs on the OpenAI Responses API at `https://api.openai.com/v1` on your ChatGPT plan: tokens are
  refreshed before they expire and once after a 401, the model is picked from the plan's list (no default), and a
  plan usage limit is reported with its reset time. `crab logout chatgpt` (or `/logout chatgpt`) revokes the sign-in
  and deletes the file. `crab acp` uses a saved sign-in; `crab serve` refuses `chatgpt`, as the Sign in with ChatGPT
  terms (section 3.1) do not allow giving other programs an API on your plan. `--provider codex` and
  `--allow-codex-token-reuse` are removed: `--provider codex` is an error that names `--provider chatgpt`, and a
  stored session that ran on `codex` resumes on `chatgpt` with one notice (#142).

## [0.4.2] - 2026-12-13

### sandcrab-agent (formerly crabagent)
- Over ACP, a client that advertises `clientCapabilities.session.compaction` gets compactions as standard
  `compaction_update` notifications (`in_progress`, then `completed`, `failed` or `cancelled`) with the reason,
  method and token counts in `_meta.sandcrab`. `/compact` sent as a prompt compacts the conversation without a
  model turn, and the agent lists it in `available_commands_update`. Clients that do not advertise the
  capability get the `usage_update` of 0.4.1 unchanged (#135).

## [0.4.1] - 2026-12-13

### sandcrab-agent (formerly crabagent)
- Use SubQ with `--provider subq` and `SUBQ_API_KEY`, or save the key with `/login subq` and choose a Savant model
  (#136).

### Security
- On Docker Desktop, an `unrestricted` Docker sandbox no longer reaches the host through `host.docker.internal`, which
  exposed services bound to the host's loopback.

### Fixed
- SubQ's encrypted reasoning (`rt1.…`) is no longer shown as thinking, sent to ACP and `serve` clients or written to
  the session journal.

## [0.4.0] - 2026-12-11

`crabagent` becomes `sandcrab-agent`, with the old names supported through 0.4.x. The new `serve` mode exposes the
Responses API and session management. Tools and skills load on demand, and the agent sizes tool output and compacts
history to stay within its context budget.

### sandcrab-agent (formerly crabagent)
- **Renamed `crabagent` to `sandcrab-agent`**: the binary, the variables (`SANDCRAB_AGENT_*`), the scripts and the
  docs (`docs/sandcrab-agent.md`). During 0.4.x the old names keep working: `crabagent` is a second binary of the same
  program (its `--version` says `crabagent <version>`; the release archive holds a `crabagent` link, `install.sh` links
  both), every `CRABAGENT_*` variable is read from the environment and from `.env` when its `SANDCRAB_AGENT_*` name is
  not set, with one notice on stderr, and the static musl archive ships as both
  `sandcrab-agent-<version>-<arch>-unknown-linux-musl.tar.gz` and `crabagent-<version>-<arch>-unknown-linux-musl.tar.gz`
  (`scripts/package-sandcrab-agent-musl.sh`; the old script name runs it). The `.env` guard and the host-sandbox key
  scrubbing cover both spellings. On the wire, ACP `agentInfo.name`, the `User-Agent`, the MCP `clientInfo.name` and
  the `codex` provider's `originator` header now say `sandcrab-agent` (#23).
- `sandcrab-bench agent --agent` (was `--crabagent`, still accepted; variable `SANDCRAB_BENCH_AGENT`) (#23).
- A command-line session's sandbox has no TTL: it lives until the session ends, instead of being removed under an
  idle session after the 30-minute default (`sandcrab-agent acp` already set none) (#24).
- `crabd` is found next to the `sandcrab-agent` binary (links resolved, so an installed release finds its own) after
  `--crabd` and `$SANDCRAB_CRABD`, before the cargo build path (#24).
- **Context budget enforced in CI**: a `cargo test` (`sandcrab-bench`, `src/agent/budget.rs`) builds the fixed prefix
  of an `acp --host-sandbox` session with the agent's own code (0, 20 and 100 MCP tools), and of a sandboxed session on
  the `base` template, counts it in `o200k_base` tokens and fails when it grows past its ceiling. The accepted target
  is 2,500 tokens; until it is met the ceiling is today's count, a ratchet that must be lowered when the prefix shrinks.
  `sandcrab-agent --context-report` prints the host-sandbox prefix part by part, and refuses a task or subcommand (#25).
- Sessions discover process, transfer and MCP tools with `tool_search` and invoke them with `tool_call`.
  Their schemas enter the conversation when requested (#26).
- A tool result is sized to the room the conversation has left: one round may take a twelfth of what is left in the
  window minus the answer reserve (at 2 bytes a token), shared by its calls, between 2 KiB and `--max-result-bytes`
  (was: up to 96 KiB each, a quarter of the window per round). A cut result says how to ask that tool for less
  (`offset`/`limit`, `pattern`/`root`/`glob`, `path`/`depth`, filtering a command). In the #27 benchmark with a 70% compaction trigger,
  `large-output` sent 132,461 tokens instead of 244,451 and the 50-prompt `long-session` sent 7,643,288 instead of
  7,987,559. The `typical` task was unchanged.
- The agent first stubs old tool results at a compaction trigger, keeping the originals in the session journal. If
  needed, it asks for a summary using the original cached history and drops old rounds only as a last resort.
  The default automatic trigger is 40% of the usable context window, configurable with `--compact-at` (#28).
- Stored sessions list quickly from small summaries. Use `sandcrab-agent sessions title <id> <title>` to name
  a session, `sessions title <id> --clear` to clear its title, and `sessions delete <id>` to remove it (#30).
- **Skills loaded on demand**: sessions find `SKILL.md` directories (`<dir>/.agents/skills/<name>/SKILL.md` of the
  session's directories over ACP, never `$HOME`; the same plus the user's `<state root>/agent/skills` in the CLI)
  and give the model a short `<available_skills>` index in the first user message. The model reads a skill with
  `file_read` when it needs it, so no tool is added and the fixed prefix does not grow. A resume adds a
  `<skills_updated>` block only when the skills changed, and compaction keeps the newest index.
  `--host-owned skills` turns all of it off (#38).
- ACP usage updates include each model request's uncached input, cache reads, cache writes and output tokens (#55).
- Session events are stored and can be replayed: a saved session writes every event as one JSON line to `<id>.events`
  beside its journal (`0600`, created with the journal and never without it; a
  resumed session continues the `seq` numbers), read back with `store::read_events`. Any number of readers can follow
  a running session with `EngineHandle::subscribe(after_seq)` and each gets the same stream, in order, with no gap and
  no duplicate, whenever it attaches; a slow reader loses nothing, memory holds only a bounded tail, and a reader
  behind it reads the file back once, line by line (#70).
- The engine can leave tool calls to its caller: calls of the tools named in `EngineConfig::caller_tools` are announced
  with a `ToolCallWaiting` event instead of running in the sandbox, and the caller answers them with
  `EngineHandle::submit_tool_result`. Several can wait at once beside sandbox calls, a round of only caller calls never
  starts the sandbox, an unanswered call becomes a `caller_tool_timeout` error the model sees after
  `caller_tool_timeout` (default 300 s), and a cancel or close ends the wait at once (#71).
- The engine can start its sandbox only when a tool call needs one and stop it while the session is idle:
  `SandboxExecutor::lazy` starts none until the first call that runs in the sandbox (text, caller-tool and MCP rounds
  start nothing; calls that wait together share one spawn), and with `EngineConfig::sandbox_idle_timeout` the sandbox
  is stopped between turns once that time has passed, reported with a `SandboxStopped` event (one still starting is
  kept and tried again a timeout later; `ToolExecutor::stop_idle` returns an `IdleStop`). The next prompt then tells
  the model the sandbox is new, and its next sandbox call starts a fresh one. The command line and `sandcrab-agent acp`
  still start the sandbox with the session (#72).
- A tool call that runs longer than 3 s prints a `still running` line (then every 30 s), a session whose sandbox could
  not start no longer ends with `interrupted`, and `never falls back to another backend` is said once (#86).
- A provider with no default model (OpenRouter, a custom base URL) no longer stops the start right after `/login`:
  on a terminal the agent lists the provider's models, asks for a filter, saves the pick as that provider's model and
  goes on. Without a terminal the error is unchanged (`--model` or `SANDCRAB_AGENT_MODEL`) (#91).
- At an idle prompt of the REPL, a second Ctrl-C in a row now quits (the first prints how to leave); before, only Ctrl-D
  or `/exit` did, and Ctrl-C did nothing visible. Ctrl-C on a line with text only clears it and does not count. During a
  turn Ctrl-C still interrupts the turn.
- A caller's answer that lands as its tool call times out or is cancelled is no longer lost: when
  `submit_tool_result` takes it, it is the call's result (also when a second cancel stops the turn without
  waiting), and otherwise the caller gets an `Error` event (#96).
- Host-sandbox callers can declare which other providers' proxy key variables reach `bash` and `process_start`.
  The session's own model key stays out of both tools' inherited environments (#103).
- Embedding hosts can declare the features they provide at startup or during ACP initialization. Sessions can run
  without a journal or agent-managed compaction (#106).
- Host-sandbox commands now strip copies of the session model key under any inherited variable name (#110).
- The Responses API translation layer validates requests, reports sandbox tool results as SDK-compatible MCP calls,
  and can replay the same response stream from recorded engine events (#111).
- `sandcrab-agent serve` exposes Responses, model listing and session management over a private Unix socket
  or a loopback TCP listener with bearer authentication. Idle sessions close after `--session-idle-timeout`
  and resume from their journal; a continued session keeps its template, working directory and mounts (#112).

### Rootfs (libkrun, Firecracker)
- A pinned template's cached rootfs is keyed from the host-local pin: a cache hit runs no `docker`, so libkrun starts
  with Docker quit. A miss still asks Docker for the image ID, checks it against the pin and builds (#24).

### SDK
- `VercelConfig::images` maps a template to a `TemplateImage` (`image` and the image's recorded `env`) instead of an
  `ImageRef`; `ImageRef::parse(..)?.into()` gives the entry without an `ENV` (#87).

### Benchmarks
- `sandcrab-bench agent`: `crabagent`'s context and resource baselines with a fake model and a fake MCP server on
  loopback (fixed prefix with 0, 20 and 100 MCP tools, tokens per scripted task, resident memory, start time, binary
  size; tokens counted locally with `o200k_base`, no provider call). Linux numbers for v0.3.0 and proposed targets in
  `docs/bench/agent-baseline.md` (#21).

### Fixed
- Ctrl-C (or `SIGINT` sent to the process) interrupts the running turn in the `sandcrab-agent` REPL again, as `/help`
  promises: the line editor had replaced the agent's `SIGINT` handler, so a long command ran to its end. One-shot `-p`
  mode was not affected (#82).
- On libkrun and Firecracker, commands run with the image's `ENV` (`HOME=/home/sandcrab`, `XDG_*`, `PATH`, ...) and the
  caller's env on top, as on Docker. `HOME` was the working directory, so caches and dotfiles (an npm cache, git config)
  landed in the mounted project. The rootfs cache records the image's `ENV` now (pipeline version 3), so each template's
  rootfs is rebuilt once after the upgrade, which needs Docker running (#83).
- On macOS, destroying a libkrun sandbox sets owner-only host permissions (`0700` for
  executables, else `0600`) on newly created files in writable LinuxComplete shares, so scripts made
  executable in the guest run on the Mac (#84).
- On Vercel, commands run with the image's `ENV` (`HOME=/home/sandcrab`, `XDG_*`, `PATH`, ...) and the caller's env on
  top, as on Docker, libkrun and Firecracker. `HOME` was the working directory, a synced mount, so caches and dotfiles
  were copied back to the host. `templates/push-vercel.sh` now prints a `[vercel.images.<template>]` entry with `image`
  and the image's `env`; an entry that is only the reference still works without the `ENV`, and `doctor` warns about it.
  In upload mode the managed image's `ENV` is not read, so `doctor` asks for an `env` list with a `HOME` outside the
  working directory. Push the template images again, or add `env` to their entries, to get the fix (#87).

## [0.3.0] - 2026-12-07

### Release
- Release archives now include a standalone static musl `crabagent` for x86_64 and aarch64 Linux (`crabagent-<version>-<arch>-unknown-linux-musl.tar.gz` with `.sha256`), built by `scripts/package-crabagent-musl.sh` (#15, #17).

### crabagent
- **`crabagent acp --host-sandbox`** (cargo feature `host-sandbox`, on by default): for a host program that already
  isolates `crabagent`, the session's tools run in the agent process through `sandcrab-guest`'s tool code, with no
  backend, template, `crabd`, Docker or `/dev/kvm`. Isolation comes entirely from the caller; the model key is kept out
  of `bash` / `process_start` environments but stays readable by the same user, so callers should pass a proxy token.
  ACP only, never a default or fallback, refused with `--backend` / `SANDCRAB_BACKEND`, `--fake-executor`,
  `--template`, `--network` and `--env`, and announced on stderr at every start. `readOnlyDirectories` holds for the
  file tools. The second deliberate exception to invariant 2 (AGENTS.md §2).
- `sandcrab-guest`: `tools::exec::bash_cancellable` (a `bash` call stopped by a cancel future, partial output kept) and
  `ToolContext::env_remove`.
- `cargo check -p sandcrab-agent --no-default-features` no longer warns about `REAP_PAUSE` (#12).

## [0.2.0] - 2026-12-03

Two tracks: the first cloud backend (Vercel Sandbox) with synced mounts, protocol 0.4 and server API 1.1; and
`crabagent` grown from a test harness into a coding agent with several model providers, an Agent Client Protocol mode,
MCP tools, cancellation that reaches the sandbox, sessions that resume, and context management.

### Breaking changes (upgrade notes)

Stop every running `sandcrab`, `crabagent` and bench process before upgrading, then:

- **Protocol 0.4.** Host and `crabd` must come from the same build: a 0.4 host refuses a 0.3 `crabd` and the other
  way round. Rebuild `crabd` (`scripts/build-crabd.sh`); microVM rootfs images are rebuilt on first use (their cache
  key includes the `crabd` digest). Template images carry no `crabd` and need no rebuild.
- **Server API 1.1 is additive.** It only adds to 1.0: a 1.1 server serves 1.0 clients, and the TypeScript SDK 0.2.0
  still works with a 1.0 server (without synced mounts).
- **`Sandbox::set_ttl` and `Sandcrab::set_ttl` (Rust SDK) are `async`**: add `.await`. On the vercel backend the call
  extends the provider session before the new TTL counts.
- **Struct literals of `WorkspaceMount`, `HostMount` and `BackendCapabilities`** need the new fields (`sync`,
  `delivery`; `supports_sync`).
- **`crabagent --provider openai` is now the OpenAI API preset** (Responses API at `https://api.openai.com/v1`). It
  used to be another spelling of `openai-compatible`; use `--provider openai-compatible --base-url ...` for any other
  OpenAI-compatible server.
- **`crabagent`'s `bash` stops everything it started when the command exits**, not only its process group: a
  background or `setsid` child no longer outlives the call. Use `process_start` for programs that should stay.
- **Session journal format 2.** Sessions written by 0.2.0 are refused by older `crabagent` builds; 0.2.0 still reads
  format 1. The `--transcript` log is gone: the journal replaces it.
- **Synced mounts on vercel are served to the server's own uid only**: run one `sandcrab server` per user.

### Cloud backend: Vercel Sandbox
- **Vercel Sandbox backend** (`sandcrab-backend-vercel`, `--backend vercel`, SDK feature `vercel`, `backend = "vercel"`
  in the server config): the first cloud backend. One provider microVM per sandbox, driven by an owned REST client;
  the same `crabd` protocol over a WebSocket on the sandbox's public port, guarded by a 256-bit token per sandbox.
  Egress is denied in the create call; `egress_restricted` is enforced by the provider's domain allowlist (Rust SDK
  only). Orphans are reaped by name prefix. Reports `hardware_isolated: true`, `multi_tenant_safe: true`,
  `supports_host_dir_mounts: false`, `supports_sync: true`. Never a fallback. No forwards, no published ports and no
  self-test in this version. Verified live in both `crabd` modes: `upload` on the provider's managed image (a spawn
  takes 5.8 to 8.2 s) and `image` (the default) with the `base` template pushed by `templates/push-vercel.sh` (2.6 to
  3.8 s), both through a relay; the 2 s spawn target without a relay is not shown yet. Guide:
  [docs/cloud-vercel.md](docs/cloud-vercel.md); design as built:
  [docs/design/cloud-backend-vercel.md](docs/design/cloud-backend-vercel.md).
- **Synced mounts.** A host folder is copied into the sandbox at spawn and copied back on demand and at destroy, on
  backends that cannot share one. Core: `SyncSpec` (ignore globs), `MountDelivery` (`Live` / `Synced`), limits
  (`[sync]`: bytes, entries, one file, syncs at once), conflict detection by a tree fingerprint, staging then commit.
  Rust SDK: `Sandbox::sync_out`, `Sandbox::destroy_with`, `sync_config` on the builder, `SandboxError::SyncFailed` and
  `ConnectionLost`. A read-only synced mount is sealed in the guest (`EROFS`).
- **`sandcrab-archive`**: one packer and one safe unpacker for workspace archives, shared by host and guest. Both
  directions are treated as hostile: traversal, absolute paths, hard links, special files, setuid bits and a symlinked
  parent are refused; long-name entries over the path limit, pax and GNU sparse entries are refused at the header;
  every byte counts against the limits before it is buffered.
- `sandcrab doctor --backend vercel` (`vercel:*` checks: config, `crabd` pin, token, project, images, session limit)
  and `--vercel-config`. A manual, approval-gated workflow for the live e2e (`e2e-vercel.yml`); the TypeScript SDK's
  unit tests and its vercel e2e on a fake provider in CI.

### Agent harness: crabagent
- **Model providers** behind one `LlmClient` boundary, each an owned client (no provider SDK): the Anthropic Messages
  API, OpenAI Chat Completions and the OpenAI Responses API. `--provider anthropic | openai-compatible | openrouter |
  opencode | openai | codex`, presets with their own base URL and key variable, `--base-url`, `--api-key-env`,
  `--wire-api responses`. `codex` (reuse of a ChatGPT sign-in) is refused unless `--allow-codex-token-reuse`. Recorded
  OpenRouter streams are replayed in tests; reasoning details and server-reported cost are kept. Guide:
  [docs/crabagent.md](docs/crabagent.md#model-providers); design: [docs/design/agent-providers.md](docs/design/agent-providers.md).
- **A session engine** (`engine`): one task per session owns the history and the sandbox; operations in, ordered events
  out; timing marks (`--timings`). `--rw` / `--ro` host mounts.
- **Sessions that resume**: an append-only journal per session under `<state root>/agent/sessions/`, written every step,
  so a killed process resumes mid-turn. `crabagent sessions`, `--resume <id>`, `--continue`; a resume runs in a new
  sandbox with the stored mounts and refuses different ones unless `--override-mounts`. The provider is recorded; a
  resume on another provider is refused. `AGENTS.md` / `CLAUDE.md` of mounted host directories are loaded into the
  first user message.
- **`crabagent acp`**: an Agent Client Protocol server on stdin / stdout, one sandbox per session (started in the
  background), permission requests, modes and config options, the same provider selection as the command line. Every
  way out is bounded at 8 s; a hidden `reap-on-exit` watcher removes the Docker sandboxes of a killed agent, and a new
  `crabagent acp` removes what a predecessor left.
- **MCP tools** from the host (streamable HTTP client), named and marked with the host's own names in ACP, bounded tool
  definitions, never proxied. Interop is tested against the official TypeScript SDK server. MCP tools run from the
  agent process on the host, not through `crabd` (a documented exception to invariant 2: they are the host's own tools,
  reached with the host's token); every sandbox tool still goes through `crabd`.
- **Cancellation reaches the sandbox**: a cancelled turn stops a running `bash` (SIGTERM, 500 ms, SIGKILL to its process
  tree, through `crabd`'s process API) and returns its partial output; pending permission requests and MCP calls are
  dropped (the MCP server is sent `notifications/cancelled`).
- **Context management**: a context window per model family (`--context-window`), a meter from the provider's own
  counts, result caps (96 KiB per tool result, a quarter of the window per round), automatic compaction at 80%
  (`--compact-at`, `--context-reserve`) and `/compact`, with the user's own words kept by the harness; a "too long"
  answer compacts and retries once. Per-prompt limits: `--max-turns`, `--max-retries`, `--max-wall-secs`,
  `--max-turn-tokens`, `--max-turn-cost`, `--loop-limit`.
- Review fixes ([docs/reviews/agent-harness-review.md](docs/reviews/agent-harness-review.md)): model clients follow no
  redirect, bound what a server sends and redact Anthropic errors; a `.env` file cannot send an exported key to another
  base URL; instruction files are opened below the verified directory without following links; a journal is resumed
  under its lock and only a torn tail is cut; model failures are classified from status and error type.
- Docker backend: owner labels carry the owner process's start time, so a reused pid no longer keeps an orphan;
  `ReapScope::OwnerGone` removes the containers of one owner.

### Protocol and server API
- **Protocol 0.4**: the connection verbs `workspace.import` and `workspace.export`, the `hello` feature
  `workspace.sync` and `start_id`. `crabd serve --ws` (WebSocket listener, token required, pings), `crabd prepare`
  and `crabd seal` for cloud sandboxes.
- **A control connection that reconnects** (opt-in per backend; vercel only): calls in flight fail with
  `CONNECTION_LOST` (may have run) and are never sent again, the next call reconnects, a `crabd` that restarted or a
  session that ended becomes `backend_exit`.
- **Server API 1.1**: `delivery` and `ignore` on a mount, `sandbox.sync`, `sync` on `sandbox.destroy`, `mounts_live`
  and `mounts_synced` in the capabilities, the feature `sync`, error codes `SYNC_FAILED` (-32109) and
  `CONNECTION_LOST` (-32110), `mounts_lost` on `sandbox.destroyed`, reason `backend_exit` (sent on vercel).
  On vercel a synced mount is served only to the server's own uid (one server per user).
- **TypeScript SDK on API 1.1**: synced mounts with `ignore`, `sandbox.sync()`, `destroy({ sync })`, `mountsLive` /
  `mountsSynced`, `SyncFailedError`, `ConnectionLostError` (code `SANDBOX_CONNECTION_LOST`). A 1.0 server is still
  served, without synced mounts.

### Other
- `scripts/install.sh`: installs a release on Linux (x86_64, arm64) and macOS arm64. Verifies the archive
  against the release's `SHA256SUMS` and `crabd` against `crabd.sha256`, unpacks under `~/.sandcrab/dist`, links the
  binaries into `~/.local/bin`. No root. `SANDCRAB_INSTALL_FROM` installs from a local directory.

## [0.1.0] - 2026-12-01

First release: Phase 1 (V1), the libkrun backend flow (Phase 2, partial) and the server and SDK milestone. Linux
(x86_64, arm64) and macOS (Apple Silicon; ad-hoc signed, not notarized).

### Breaking changes (upgrade notes)

Stop every running `sandcrab`, `crabagent` and bench process before upgrading, then:

- **Protocol 0.2, connection auth.** Host and `crabd` must come from the same build: rebuild `crabd`
  (`scripts/build-crabd.sh`). The Docker backend starts `crabd` with `--auth-token-file`, which older builds do not
  have. See [docs/protocol.md](docs/protocol.md#authentication-auth).
- **libkrun helper protocol v2.** A `sandcrab-krun` helper and a backend from different builds refuse each other:
  re-run `sandcrab libkrun install --helper <path>` after every rebuild.
- **Stamped, read-only rootfs caches** (Firecracker, libkrun). Images are now `0444` with a stat stamp in their
  `manifest.json`. Older entries are converted on first use; a cache owned by another user fails that first use
  (rebuild it as its owner).
- **Host-local template pins.** Committed `sandcrab.toml` manifests no longer carry image IDs. Hosts with existing
  images run `sandcrab template pin --all` once (or rebuild with `templates/build.sh`).
- **No user namespaces in microVM sandboxes** (guest hardening, as on Docker): rootless container tools and `bwrap`
  do not work there, and Chromium-based browsers need `--no-sandbox`.
- **Unpinned template images are refused** on libkrun and Firecracker (Docker already refused them unless
  `--allow-unpinned`).
- **`DockerDev` is renamed `Docker`**; the old type names remain as deprecated aliases (see Changed).

### Added
- **libkrun backend** (`sandcrab-backend-libkrun`), hardware-isolated microVMs on Apple Silicon macOS
  (Hypervisor.framework) and Linux x86_64 KVM ([design](docs/design/libkrun-backend.md)). One signed `sandcrab-krun`
  helper process per sandbox becomes the VMM (JSON `HelperConfig` on stdin, stdin as the lifeline); libkrun and
  libkrunfw are `dlopen`ed at runtime from SHA-256-pinned paths (no link-time dependency; the crate builds and tests
  without libkrun). ext4 block rootfs from the shared pipeline plus a per-sandbox scratch disk; `crabd init` as
  PID 1; control and tool ports over vsock mapped to host Unix sockets. **Live virtio-fs workspaces** (`rw` / `ro`,
  read-only enforced by the host server, share roots pinned by fd), the sandbox user defaulting to the host uid:gid.
  Published ports over `crabd` tunnels on `127.0.0.1`. TSI is never enabled implicitly. Linux: per-helper cgroup v2
  leaf under a delegated parent (`SANDCRAB_LIBKRUN_CGROUP`; `memory.max` = guest RAM + 128 MiB, `pids.max` 64).
  Capabilities: `hardware_isolated: true`, `multi_tenant_safe: false`, `supports_host_dir_mounts: true`.
- libkrun `network.policy = unrestricted` without TSI (design §9.1). The helper attaches a virtio-net NIC
  (`krun_add_net_unixstream`, DHCP by `init.krun`) to a pinned userspace netstack (passt on Linux, gvproxy on macOS)
  through its own default-deny egress filter: host loopback (including gvproxy's `192.168.127.254` alias), the host's
  own addresses and on-link subnets, private / metadata / reserved ranges and SMTP are dropped; the gateway serves
  only DNS and DHCP. The netstack runs as the user with no listening socket and exits with the helper; the helper
  waits for it to answer before the VM boots and fails the spawn if it stays silent. Without it, `unrestricted` is
  `PolicyUnenforceable` (never a TSI fallback).
- `sandcrab libkrun install` (`--from-source`, `--fw-from-source`, `--force`, `--helper`, `--no-helper`,
  `--no-netstack`, `--dry-run`): pinned libkrun + libkrunfw (Homebrew bottles on macOS, built from the pinned tags
  with `BLK=1 NET=1` on Linux), the pinned netstack, and the signed helper with its install record.
  `scripts/fetch-libkrun.sh` (also `--netstack-only` / `--no-netstack`), `scripts/sign-krun-helper.sh` (ad hoc or
  `SANDCRAB_SIGN_IDENTITY`), `entitlements.plist`. `sandcrab doctor` gains the `lk:*` checks (hypervisor, helper,
  artifacts, crabd, mke2fs, case-insensitive workspace volumes, cgroup, netstack, orphans). CLI `--backend libkrun`
  (alias `krun`); SDK feature `libkrun` (opt-in, `.libkrun(LibkrunConfig)`); CLI default features are now `docker`,
  `firecracker` and `libkrun` (each compiles to nothing off its targets). Setup:
  [docs/hosting.md](docs/hosting.md#2-macos-apple-silicon).
- crabagent: `--backend libkrun` (macOS Apple Silicon, Linux) and `--backend firecracker` (Linux), through the same
  `sandcrab-sdk` cargo features and `cfg` gating as the CLI (a backend not compiled in is a clear error, never a
  fallback). libkrun uses the CLI's config: host-dir workspaces over virtio-fs, `--network unrestricted` through the
  pinned netstack (the deprecated TSI opt-in is not offered). The session's backend line reports the backend's
  declared capabilities. New ignored test `libkrun_e2e`.
- `sandcrab-rootfs` crate: the OCI → ext4 rootfs pipeline, extracted from the Firecracker backend and shared with
  libkrun, now arch-aware (`--arch linux/amd64|linux/arm64`, arch in the cache key). Multi-arch template
  Dockerfiles and `templates/build.sh --platform`; `scripts/build-crabd.sh` cross-compiles `crabd` on macOS with
  `rust-lld`.
- Published ports on the microVM backends: protocol verb `tunnel.open` and `crabd` tunnels to guest loopback ports,
  a core `127.0.0.1` port forwarder (`PortForwards`), wired into Firecracker and libkrun. See
  [docs/protocol.md](docs/protocol.md#tunnels-tunnelopen-port-forwarding).
- Docker backend on macOS (Docker Desktop): a `tcp` transport (`DockerTransport`, default on macOS, `unix`
  elsewhere, override with `SANDCRAB_DOCKER_TRANSPORT=unix|tcp`). `crabd` serves a Unix socket in a per-sandbox
  tmpfs volume and a hardened relay container (`crabd relay`) publishes it on `127.0.0.1` only, with an ephemeral
  port. The sandbox container's network is unchanged, so `disabled` is still network mode `none`. `sandcrab doctor`
  shows the transport; `reap_orphans` also removes relay containers and socket volumes. See
  [docs/hosting.md](docs/hosting.md#23-docker-on-macos-docker-desktop).
- Connection authentication (protocol **0.2**): `crabd serve --auth-token-file` requires an `auth` frame with a
  per-sandbox 256-bit token as the first frame of every connection (tools, reconnects, `tunnel.open`), compared in
  constant time; anything else gets `-32008 UNAUTHORIZED` and the connection is closed. The Docker backend always
  uses it (both transports); the token is passed as a 0400 file that `crabd` deletes, held in memory by
  `sandcrab_core::AuthConnector`, and redacted in `Debug`. The SDK maps `UNAUTHORIZED` to a fatal `unauthorized`
  tool error.
- microVM guest hardening (Firecracker, libkrun), to Docker parity: `crabd init` empties the capability bounding
  set, `crabd serve` sets `no_new_privs`, a cgroup v2 `/sandbox` with `pids.max` 1024, a
  `nosuid,nodev,noexec` `/tmp` tmpfs, core dumps off. Then hardening sysctls before any sandbox code runs
  (`user.max_user_namespaces=0`, `kernel.unprivileged_bpf_disabled=1`, `vm.unprivileged_userfaultfd=0`,
  `kernel.io_uring_disabled=2`, `kernel.perf_event_paranoid=3`, `kernel.kptr_restrict=2`, `kernel.dmesg_restrict=1`,
  `fs.protected_*`, `fs.suid_dumpable=0`), and read-only `/proc/sys` (and Docker's other `ReadonlyPaths`) and
  `/sys`. List in `sandcrab_protocol::init::HARDENING_SYSCTLS`; details in
  [docs/design/guest-seccomp.md](docs/design/guest-seccomp.md) (a guest seccomp profile was evaluated and deferred).
- `sandcrab template pin <names>|--all`: adopt images already present as host-local pins, with a warning.
  `sandcrab_core::pins` (`PinStore`, `TemplatePin`, `effective_pin`), `SandcrabBuilder::template_pins_dir`,
  `SandboxManager::pin_store`.
- Firecracker egress policy in `scripts/fc-net-setup.sh`: outbound SMTP (rejected with a reset) and reserved ranges
  blocked, the uplink's own subnets and gateway treated as private; `--allow-smtp` to opt out.
- Bench: libkrun backend (macOS helper RSS sampler, Linux cgroup/PSS), Firecracker VMM memory and CPU probes,
  `--host-label` (replaces the hostname in the file name and the JSON), smoke / standard / full tiers, and a
  per-host report (`scripts/bench-report-data.py`, `docs/site/bench-report.html`).
- Bench: TL;DR page `docs/site/benchmarks.html` (headline latency, idle memory/CPU and density per host and
  backend), generated by `scripts/bench-tldr-data.py`, which fails the build if a new run breaks one of the page's
  claims (`--self-test` checks that it would).
- Bench: `sandcrab-bench preflight --tier smoke|standard|full`, a one-minute check that a run at that tier would be
  valid on this host (load, memory, density budget, storage, disk, backends, drift probe); `run` preflights and
  refuses a Standard/Full run predicted invalid unless `--force`.
- Bench: tier-aware validity (`tier`, `valid_for_tier`, `tier_invalid_reasons` in results) and
  `sandcrab-bench recheck` (`--write` adds the tier fields to older files).
- Phase 1 (V1): `crabd` guest tools over length-prefixed JSON-RPC 2.0, persistent workspaces, the Docker backend,
  the Firecracker backend, SDK, CLI, `crabagent`, and the benchmark harness.
- CI (GitHub Actions, hosted runners only; [docs/ci.md](docs/ci.md)): `ci.yml` runs fmt, clippy and unit tests on
  Linux x86_64, Linux arm64 and macOS arm64 plus the static musl `crabd` build, behind one always-reporting `ci-ok`
  check (docs-only PRs skip the heavy jobs). `release.yml` builds per-target tarballs and `SHA256SUMS` on a `v*` tag
  and opens a draft GitHub release (no build cache). `e2e.yml` runs the Docker and Firecracker (hosted `/dev/kvm`)
  e2e suites nightly and on demand; libkrun e2e stays a local run on a Mac.
- `scripts/package-release.sh <target> [--out] [--expect-version] [--dry-run]`: builds one release archive
  (`sandcrab`, `crabagent`, `sandcrab-krun`, static `crabd`, templates, a generated `INSTALL.md`) natively, the same
  way CI does.

### Changed
- Template image pins are **host-local** ([docs/template-pins.md](docs/template-pins.md)). Image IDs do not reproduce
  across hosts, so committed `sandcrab.toml` manifests no longer carry `sha256` / `sha256_by_arch`; a fresh host's
  build used to be refused until someone re-pinned it by hand. `templates/build.sh` now records each built image ID
  under `$SANDCRAB_TEMPLATE_PINS`, else `<$SANDCRAB_HOME or ~/.sandcrab>/template-pins/<name>/<version>/<arch>.json`
  (pinning is the default; `--no-pin` skips it, `--pin` is a no-op), and spawns verify against that pin. This is local
  integrity ("unchanged since this host built it"), not provenance. Reproducible template content digests are a planned
  follow-up.
- `sandcrab_core::verify_template_image` / `verify_template_image_for` are replaced by
  `verify_image_pin(verifier, image, pin)`; the pin comes from `ResolvedSpec::image_sha256`, which the manager now
  resolves with `pins::effective_pin` (host-local pin, else legacy manifest pin). `ManagerConfig` gains
  `template_pins`.
- The libkrun and Firecracker backends refuse a template rootfs with no pin (they used to warn and continue).
- `sandcrab template list --json`: `sha256` → `pin { image_id, origin, path }`.
- The `DockerDev` backend is renamed to `Docker` and is now an officially supported backend (hardened, shared kernel;
  reports `hardware_isolated = false`, `multi_tenant_safe = false`). `BackendKind::DockerDev` → `BackendKind::Docker`,
  `DockerDevBackend` / `DockerDevConfig` → `DockerBackend` / `DockerConfig` (the old names remain as deprecated type
  aliases; `docker-dev` is still accepted in config, CLI and bench arguments).
- `SandboxError::InsecureBackendRejected` → `SandboxError::HardwareIsolationRequired`, raised when
  `require_hardware_isolation` is set and the selected backend cannot provide it.
- Container label `sandcrab.backend=docker-dev` → `sandcrab.backend=docker` (the reaper still cleans up both).
- libkrun helper protocol: `HELPER_PROTO_VERSION` 2. `PinnedFile` and `DiskSpec` gain `stamp`, `NetstackSpec` gains
  `avx2`. `KrunLibs` gains `netstack: Option<NetstackBin>`, `LibkrunConfig` gains `netstack_dir`, `HelperConfig`
  gains `netstack` (network `userspace`).
- Rootfs cache: images are `0444` and their `manifest.json` records `rootfs_stamp`; libkrun/libkrunfw and netstack
  manifests record `stamp` (see Security).
- Firecracker tap leases live in one host-wide, per-user lock dir (`/run/user/<uid>/sandcrab/taps`, else
  `$XDG_RUNTIME_DIR/sandcrab/taps`, else `$TMPDIR/sandcrab-<uid>/taps`; `TapPoolConfig::lock_dir`), so processes with
  different `SANDCRAB_HOME`s no longer lease the same tap.
- vsock tunnels: `crabd` closes a tunnel on target EOF, and a client's half-close is not forwarded (optional in
  `PortForwarder`), because a host `SHUT_WR` breaks the stream on both microVMs.
- `list_dir` no longer stats entries below the requested depth, and scratch images zero their inode tables at format
  time (faster large-tree workspaces and spawns).
- Site: the landing, site nav and README point to the benchmarks TL;DR page; the full report
  (`docs/site/bench-report.html`) is linked from the TL;DR page's bottom, the presentation and the README, and
  shows each run's tier and tier validity.

### Deprecated
- libkrun TSI opt-in (`LibkrunConfig::allow_tsi_unrestricted`, CLI `--libkrun-tsi`): still explicit and still exposes
  host loopback; an installed netstack now wins over it. Use the userspace netstack instead.
- In-manifest `[template] sha256` / `sha256_by_arch`: still parsed (`TemplateManifest` stays backward compatible) and
  honored as a fallback when no host-local pin exists (a match passes, a mismatch is refused); `sandcrab doctor` warns.
- `--allow-insecure` and `SANDCRAB_ALLOW_INSECURE`: accepted, hidden from `--help`, print a warning, and do nothing.

### Removed
- `DockerConfig::allow_insecure_dev_backend` and `BackendConfig::Custom { allow_insecure }`. Docker no longer needs
  an opt-in; the backend is still selected explicitly and never chosen as a fallback.

### Security
- Pinned files are verified through the fd that is then used, per spawn, at the cost of an `fstat` (design
  [§12.4](docs/design/libkrun-backend.md)). The rootfs cache makes images `0444` and records a stat stamp (dev, inode,
  size, mtime, ctime) next to each SHA-256 (`rootfs_stamp`); libkrun/libkrunfw and the netstack get the same
  (`stamp`, recorded at install or on first use). A stamp mismatch re-hashes through the same fd, then re-stamps or
  refuses. libkrun hands the helper the stamped root disk, which `krun_add_disk`s it by fd; Firecracker gets
  `/proc/<pid>/fd/<n>` for the root drive. Before, the root disk was trusted unchecked.
- libkrun helper: loads libkrunfw/libkrun with `dlopen("/proc/self/fd/<n>")` (macOS `/dev/fd/<n>`) after
  checking that fd, and binds libkrun's leaf-name lookup of libkrunfw to that copy (`RTLD_NOLOAD`). Removes the
  ~190 ms per-spawn library hash and the check-then-load path race (review R4/R5).
- libkrun netstack: on Linux executed through its verified fd; passt's AVX2 build is installed and pinned
  (`avx2` in the netstack manifest) and executed by the helper itself on AVX2 CPUs; an unpinned `passt.avx2` next to
  the binary is refused.
- libkrun helper binary: `sandcrab libkrun install` records it (`<helper>.pin.json`, SHA-256 + stamp); the backend
  checks it before every launch and on Linux executes it through the verified fd (without a record: trusted on first
  use per process, with a warning) (review R18).
- State directories (`artifacts/`, `bin/`, the netstack tree, `scripts/fetch-libkrun.sh` output) are created `0700`
  whatever the umask (review R18).
- libkrun egress filter drops fragmented TCP/UDP and TCP/UDP packets shorter than an L4 header, so port checks
  (SMTP) cannot be slipped past with a tiny first fragment (review R3).
- An installed libkrun netstack wins over the deprecated TSI opt-in; the opt-in is then ignored with an error-level
  log (review R12).
- libkrun and Firecracker cgroup leaves set `memory.swap.max = 0` (review R7).
- Guest hardening fails closed for every uid: a failed sysctl, read-only seal or pids cap refuses `init.configure`
  before anything is mounted (review R6). `crabd serve` sets `no_new_privs` for every tool process (before, a setuid
  binary in a microVM rootfs could regain root), and `crabd init` reaps orphaned tool processes.
- `crabd` and `crabd relay`: unauthenticated connections no longer hold connection slots; they wait in a 16-entry
  pre-auth queue that evicts the oldest (review R2).
- Docker `tcp` relay: every relay joins a dedicated `sandcrab-relay` bridge with inter-container traffic off and no
  outbound NAT, not the default bridge; a same-named network without those options is refused (review R1).
- Docker backend: the `state_dir` must be a real directory owned by the user (not a symlink); a looser mode is
  tightened to 0700 (review R14).
- libkrun and Firecracker backends, and `sandcrab libkrun install`, secure the existing state tree at construction:
  the state root and every directory down to the helper, libraries, netstack, kernel, caches, run and recovery dirs.
  A symlinked root or a foreign owner is refused; a group/world-writable directory owned by the user (e.g. a `0775`
  `~/.sandcrab` made under umask `0002`) is tightened to `0700` with a warning (review R18).
- Stat stamps record the digest they vouch for; a stamp hit counts only for that digest, so a stamp copied from
  another file cannot stand in for a pin (review N2). This is **libkrun helper protocol v3**: re-run
  `sandcrab libkrun install --helper <path>`. Older stamps re-hash once and are re-recorded.
- macOS netstack quarantine is removed through the verified fd (never by path), at backend construction and now also
  by `sandcrab libkrun install`; `doctor` warns (`lk:netstack`) while it is present (review N3).

### Fixed
- libkrun helper: dropped `PR_SET_PDEATHSIG`, which fired when the *thread* that spawned the helper exited (tokio
  blocking threads retire after 10 s idle) and could kill healthy VMs; the stdin lifeline alone ties the helper to
  its owner (review R8).
- libkrun on macOS with the hardened runtime (Developer ID, review R10): signing with the runtime now uses
  `entitlements-hardened.plist` (adds `com.apple.security.cs.disable-library-validation`), and libkrunfw no longer
  depends on `DYLD_FALLBACK_LIBRARY_PATH`, which the hardened runtime strips. `SANDCRAB_SIGN_RUNTIME=1` tests it ad
  hoc. Signing with a real Developer ID and notarization are still untested.
- libkrun on Linux: libkrun is built with `BLK=1` (and `NET=1`) and its exported symbols are checked before install;
  share roots are passed as `/proc/self/fd/<n>/.` (libkrun opens its root `O_PATH | O_NOFOLLOW`, so `/dev/fd/<n>`
  failed with `EIO`); the cgroup leaf is removed when a VM is dropped without `destroy`; the helper raises its soft
  `RLIMIT_NOFILE` to the hard limit (large multi-mount trees hit `EMFILE`).
- libkrun on macOS: the netstack's `com.apple.quarantine` attribute is cleared after its pin check, so Gatekeeper
  no longer blocks a freshly downloaded gvproxy behind a dialog.
- Firecracker: request/response traffic over vsock tunnels; `fc-net-setup.sh` is idempotent when `DOCKER-USER` rules
  already exist; the rootfs pipeline clears a stale ustar prefix when re-pathing exported entries.
- Bench: `ws_sync_back` measured at teardown for sync-back backends, the Sandcrab home used for Firecracker artifacts,
  per-arch template pins, `sampler_cpu_pct` recorded as `null` where it cannot be measured, libkrun's rounded-up
  guest RAM region matched in `smaps` (K3), the inverted `mem.vmm_overhead` skip reason.
- `scripts/build-crabd.sh` honours `CARGO_TARGET_DIR`.

### Docs
- README hero is a 3D crab-in-jar render (was a photo).
- [docs/ci.md](docs/ci.md): the CI, release and e2e workflows, how to cut a release, runners and cost, platform
  notes (glibc 2.39+, macOS quarantine, Windows through WSL2). README gains an Install section.
