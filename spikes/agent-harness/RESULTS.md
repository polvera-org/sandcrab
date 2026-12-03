# Spike: `sandcrab-agent` as a fast, owned, sandboxed coding agent

Issue #6. Date: 2026-12-02. This spike decides what to build and on which foundations. It does
not do the rewrite, and no prototype was built (see [What was not verified](#8-what-was-not-verified)).

"Computer use agent" is read here as: an agent that operates a sandboxed Linux computer through
shell, file and process tools. GUI control of a desktop is out. Browser control looks worth a
later step, but only as Playwright running inside the sandbox (the `render` template already
ships Chromium, and screenshots already reach the model as image blocks); host GUI control does
not.

## 1. Verdict

**Rig: no for now, with a seam that lets it in later.** Keep the owned Anthropic client as the
model layer. Keep `LlmClient` as the only boundary between the loop and a provider, so that a
`rig-core` adapter can be added behind a cargo feature on the day a second provider is wanted.
Do not use `rig-agent` at all.

- The owned client (954 lines: `crates/sandcrab-agent/src/llm/{mod,anthropic,sse}.rs`) already
  does everything the issue asks Rig to be judged on, and two things Rig does not do (section 3).
- Rig 0.47.2 is a capable Anthropic client now, so this is not a quality verdict. It is a cost
  verdict: 70 releases in 18 months, pre-1.0, several `[**breaking**]` entries per release, a
  higher MSRV than this workspace (1.97.1 against 1.89) and a second `reqwest` major (0.13
  against 0.12). What Rig sells is provider coverage, which the issue puts out of scope.
- Rig's agent runtime wants to own the loop. The loop is the product here.

**jcode: a reference to read, not a base to fork.** MIT licensed, so copying with attribution is
allowed, but the recommendation is to adapt ideas and write the code here. Per area:

| Area | Verdict | Main reason |
| --- | --- | --- |
| Server / client split, event stream | **Adapt** | Same shape we need for the JSON-RPC mode: one session engine, front ends as clients, and a small versioned public API kept apart from internal events |
| Agent loop | **Skip** (keep ours) | Ours is small and tested and echoes thinking blocks verbatim; jcode merges signatures and drops redacted thinking. One idea to take: discard partial output when a stream is retried |
| Provider layer | **Skip** | Nine providers and OAuth flows; we need one. Its Anthropic client is hand-written too, with no Rig |
| Tool set | **Skip** | Its tools run on the host with no OS sandbox; ours must run in `crabd` |
| Tool execution (parallelism, cancellation) | **Adapt a little** | jcode runs tools one at a time and parallelises only through a `batch` tool; ours is already parallel. Worth taking: per-path edit locks and moving long calls to the background |
| Compaction | **Adapt** | Background compaction swapped in when ready is the right behaviour; prefer the API's own compaction to an owned summariser |
| Prompt caching | **Adopt the rules** | Frozen tool list, static / dynamic system split, a sliding pair of message breakpoints, a cache-miss monitor |
| Memory | **Skip** | Recall goes through a remote service by default; a repo-bound agent is served by instruction files |
| Sub-agents / swarm | **Skip for now** | In jcode a sub-agent is one more session in the daemon; the same becomes possible here once the engine has an event API |
| Session persistence | **Adapt** | Append-only journal with resume; the snapshot half is not needed at first |
| TUI | **Adapt later** | 310k lines there; take the frame-rate rules, not the scope |
| Startup / performance techniques | **Adopt selectively** | Thin client that paints first, start-up marks with a budget check, shared history without copies, one keep-alive HTTP client. Its build profile and allocator are not where the speed comes from |

Section 2 holds the evidence for each row.

## 2. jcode

Source read: `https://github.com/1jehuang/jcode` at commit
`a81521549acc8dd9d92e2c42983f4df16837a898` (2026-12-02), shallow clone, read only. Nothing from
it was built or run. Paths below are relative to that clone.

**Licence.** MIT, "Copyright (c) 2025 Jeremy Huang" (`LICENSE:1-3`). It permits use, copy,
modification, sublicensing and sale; the one condition is that the copyright and permission
notice travel with "all copies or substantial portions". Sandcrab's own licence is still an open
decision (`BRIEF.md` §4.3); MIT code can be included under either option listed there as long as
the notice is kept. Vendored third-party code under `vendor/` was not audited.

**Size and layout.** 91 crates under `crates/` plus the root `src/`; about 1.04M lines of Rust,
of which about 340k are in test paths; `Cargo.lock` lists 1 011 packages. Three crates are the
real core, about 700k lines together: `jcode-base` (sessions, compaction, memory, MCP, provider
multiplexer, prompt), `jcode-app-core` (agent loop, tools, daemon, swarm) and `jcode-tui`.
Around them: provider crates split into wire and `*-runtime` halves so provider edits do not
rebuild the core (`Cargo.toml:209-211`), small `*-types` crates, and
`jcode-protocol` / `jcode-transport` / `jcode-harness-api` / `jcode-sdk` for the client side.
This is not a codebase one forks to get a small agent.

**Agent loop.** Two copies: `run_turn` for headless use
(`crates/jcode-app-core/src/agent/turn_loops.rs:18`, loop at `:47`) and
`run_turn_streaming_mpsc` for the daemon (`.../agent/turn_streaming_mpsc.rs:26`). One iteration:
repair missing tool outputs, build tools and a split system prompt, fetch messages (which may
start compaction), inject memory as a trailing user message, call the provider, consume stream
events, persist, run tools, persist, inject queued user input. A turn ends when the model
returns no tool calls. There is no cap on tool rounds; the limits are on recoveries
(`.../agent/turn_loop_policy.rs:7-18`: 5 context-limit retries, 3 incomplete-response
continuations, 5 empty-response continuations). A mid-stream retry emits `RetryRollback` so the
partial output is discarded (`turn_loops.rs:669-706`).

**Provider layer.** One large trait, `Provider` (`crates/jcode-provider-core/src/lib.rs:82`,
about 70 methods, nearly all defaulted) returning a boxed stream of `StreamEvent`; a
`complete_split` variant takes the system prompt as a static and a dynamic part for caching
(`:116-127`). Nine providers. The Anthropic one is a hand-written `reqwest` + SSE client, no SDK
and no Rig (`crates/jcode-provider-anthropic-runtime/`). Thinking is stored as one block with
the signature deltas concatenated (`turn_loops.rs:406-409`), and `redacted_thinking` data is
dropped on parse (`.../anthropic-runtime/src/sse_types.rs:43-46`); `crabagent`'s verbatim
echo of content blocks is the safer design. The OAuth path imitates another vendor's client
(`.../anthropic-runtime/src/lib.rs:379-429`); nothing there should be copied.

**Streaming.** Provider to loop: `StreamEvent`, about 30 variants
(`crates/jcode-message-types/src/lib.rs:808`). Loop to clients: `ServerEvent`, 95 variants
(`crates/jcode-protocol/src/wire/events.rs:108`). Tools do not start before the stream ends: a
finished tool block is queued (`turn_streaming_mpsc.rs:769-783`) and run after (`:1604`). Text
deltas are coalesced to 250 ms when no client is focused
(`crates/jcode-app-core/src/stream_batching.rs:1-28`).

**Tools.** Trait with `name`, `description`, `parameters_schema`, `execute(input, ctx)`
(`crates/jcode-tool-core/src/lib.rs:132-154`); registry in
`crates/jcode-app-core/src/tool/mod.rs:351-356`, stateless tools built once and shared
(`:465-588`). About 25 base tools, among them `read`, `write`, `edit`, `apply_patch`, `bash`,
`agentgrep`, `webfetch`, `websearch`, `todo`, `bg`, `batch`, `swarm`, `memory`, `browser`, and
also Gmail, calendar and macOS computer-use tools. A hand-written MCP client with one server
pool shared by all sessions (`crates/jcode-base/src/mcp/pool.rs:1-10`). **All tools run on the
host; no OS sandbox was found** (no Seatbelt, Landlock, seccomp or bubblewrap use).

**Tool execution.** Sequential by default (`turn_loops.rs:1224`,
`turn_streaming_mpsc.rs:1604`). Parallelism exists only through a `batch` tool, 10 sub-calls at
most (`.../tool/batch.rs:10`), and the loop nudges the model towards it after three single-tool
rounds. No read-only classification; per-path locks for edit tools (`.../tool/file_lock.rs`).
Each tool is a task raced against shutdown; an interrupt writes synthetic "skipped" results so
history stays valid (`turn_streaming_mpsc.rs:1606-1641`). `bash`: 120 s default timeout, 600 s
cap, process-group kill, output capped at 30 000 bytes (`.../tool/bash.rs:27-28`). Any tool
still running after 3 s is moved to the background and the model is told to poll
(`crates/jcode-base/src/config.rs:778`, `.../agent/tool_handoff.rs`). No approval prompts in
interactive use; a deterministic risk gate on `bash` commands instead
(`crates/jcode-command-risk/src/lib.rs:45-70`). `crabagent` is ahead here on parallelism and,
through the sandbox, on containment.

**Context.** Compaction thresholds: 80 % of the budget starts a background summary, 95 % forces
a synchronous hard compaction, the last 10 turns are kept
(`crates/jcode-compaction-core/src/lib.rs:6-22`; `crates/jcode-base/src/compaction.rs:1030-1125`).
The summary is swapped in when ready, so the session does not pause. The summariser is the
session's own model unless the provider has a native compaction call
(`.../compaction/summary_generation.rs:32-80`). Prompt caching uses all four breakpoints: static
system block, last tool, and a sliding pair on the last two assistant messages
(`crates/jcode-provider-anthropic/src/lib.rs:657-805`, budget comment at `:739`), with an
optional 1-hour TTL. Prefix stability is enforced: the tool list is frozen per session
(`.../agent/tool_unlock.rs:4-29`), the project instruction file is snapshotted per session
(`crates/jcode-base/src/prompt.rs:495-500`), memory is appended after the cached prefix
(`turn_loops.rs:135-148`). A cache monitor compares expected and reported cache reads
(`crates/jcode-base/src/kv_cache_monitor.rs:1-30`). Memory is JSON files recalled through a
remote ranking service by default; local embeddings are an opt-in feature.

**Sub-agents.** A sub-agent is a full session in the same daemon, created by the `swarm` tool
(`.../tool/communicate.rs:1226-1270`), with message, status, await and stop actions. File
conflicts are handled by notifying peers of touched paths
(`.../server/file_touch_service.rs:1-58`), not by isolation; no automatic worktrees.

**Sessions.** Snapshot `<id>.json` plus an append-only `<id>.journal.jsonl` under the state
directory; each save appends only what is new
(`crates/jcode-base/src/session/persistence.rs:780-791`); the snapshot is rewritten and the
journal dropped once the journal passes 512 KiB (`:799`). Resume by id.

**Server / client.** A daemon owns every session; the TUI is a client
(`src/cli/tui_launch.rs:149`). Newline-delimited JSON over a Unix socket
(`crates/jcode-protocol/src/lib.rs:1-8`), about 95 request and 95 event variants. On top of the
internal protocol sits a separate, versioned public API (`crates/jcode-harness-api`), a bridge
process for it, Rust and TypeScript SDKs, and an ACP JSON-RPC mode (`src/cli/acp.rs`). The
lesson is the layering: internal events may churn, the public surface is small and versioned.

**TUI.** `ratatui` 0.30 and `crossterm`, with an in-tree fork of two `ratatui` crates
(`vendor/ratatui-jcode`). Redraws capped at 60 fps, single-cell spinner repaint, synchronized
updates, adaptive tick rate down to a 5 s idle crawl
(`crates/jcode-tui/src/tui/app/run_shell.rs:31-71`). Markdown with `pulldown-cmark` and
`syntect`. At 310k lines the TUI is the largest part of the project.

**Performance claims and what backs them.** The README claims 71.3 MB for the first session,
about 3.3 MB per additional session, and 19.1 ms to first input (`README.md:72`, `:86`). Not
reproduced here. What the code shows:

- The memory figure is architectural: all sessions share one daemon, so an extra session costs
  only its state. The benchmark compares that with separate processes of other agents
  (`scripts/bench_headless_memory.py:1-20`), which describes the design fairly but is not a
  like-for-like process comparison.
- First input is fast because the client is thin and paints before the daemon's work is done
  (a 40 ms budget for the git probe on the first frame, `run_shell.rs:36-40`), and start-up is
  instrumented with marks and a budget check script
  (`crates/jcode-app-core/src/startup_profile.rs`, `scripts/check_startup_budget.sh`).
- Message content is `Arc`-shared, copy-on-write
  (`crates/jcode-message-types/src/shared_content.rs:8-16`), so building a request does not copy
  the history.
- One shared HTTP client with TCP and HTTP/2 keep-alive
  (`crates/jcode-provider-core/src/lib_http_client.rs:15-55`). No connection pre-warm for
  Anthropic.
- Not the build profile: `[profile.release]` is `opt-level = 1`, 256 codegen units, incremental
  (`Cargo.toml:300-304`); CI raises the level to 3; thin LTO is a separate profile; jemalloc is
  optional and off by default. Nothing to adopt there.

**How the references were checked.** The clone was read by a delegated read-only pass; about
twenty of the references above were then re-opened and confirmed line by line (loop, limits,
compaction constants, release profile, tool loops, batch cap, breakpoint budget, protocol
header, provider trait, shared content, journal append, README figures, bash limits, redraw
interval, redacted thinking). The remaining references come from that pass unchecked.

**Not confirmed in jcode:** the README numbers (nothing was run); which profile and features
the published binaries use; whether the merged thinking signatures cause API errors in
practice; the attach handshake of the TUI; the threshold logic beyond the constants read.

## 3. Rig

Checked: `rig-core` 0.47.2, published 2026-12-02 (crates.io API), source through the docs.rs
source browser. Line numbers are those of the docs.rs view of 0.47.2 and are approximate (the
scrape drops some leading doc-comment lines).

### What Rig is today

- The crate was restructured during 2026. `rig-core` (library name `rig_core`) holds wires,
  providers, streaming events and a model catalog. The agent loop moved to a separate crate,
  `rig-agent`, first published 2026-07-19. Around them: `rig-http`, `rig-reqwest`, `rig-derive`,
  `rig-memory`, and, from the changelog, `rig-basics`, `rig-ecs`, `rig-tui`, `rig-acp`,
  `rig-markdown`, `rig-rmcp`, `rig-cassette`.
- Providers in `rig-core/src/providers/`: Anthropic, OpenAI, ChatGPT sign-in, Copilot, Gemini,
  Azure, Cohere, DeepSeek, Groq, llama.cpp, Mistral, Ollama, OpenRouter, Perplexity, Together,
  xAI and about ten more; Bedrock and Vertex as companion crates.

### Against the criteria

| Criterion | Rig 0.47.2 | Owned client today |
| --- | --- | --- |
| Streaming with tool calls | Yes. Typed `StreamEvent` parts; `input_json_delta` handled (`providers/anthropic/streaming.rs` ~417); unfinished and malformed calls are reported, not run (changelog #3298, #3288) | Yes. `MessageAccumulator` (`llm/sse.rs:108-250`); invalid tool JSON becomes an error result (`agent.rs:542-554`) |
| Eager tool-input streaming | Yes. `eager_input_streaming: true` per tool, or the `fine-grained-tool-streaming-2025-05-14` beta (`providers/anthropic/wire.rs` ~94-129) | Yes (`tools.rs:16`) |
| Parallel tool calls | Model side: `parallel_tool_calls(false)` maps to `disable_parallel_tool_use` (`options.rs` ~109-127). Execution is `rig-agent`'s: bounded by `tool_concurrency`, `FuturesUnordered` (`rig-agent/src/agent/engine.rs` ~471-598) | All calls of one response run concurrently in a `JoinSet`, results in call order (`agent.rs:532-602`) |
| `cache_control` control | Good. Manual markers (system, last tool, last message block), automatic top-level caching, combined mode, 1-hour TTL for the static prefix, validation of the four-marker budget and TTL order (`completion.rs` ~869-1055, README "Anthropic prompt caching") | System block marker plus top-level automatic caching (`anthropic.rs:135-150`). No 1-hour TTL, no second breakpoint |
| Adaptive thinking, effort | Yes. `Reasoning::Effort` maps to `thinking: {type: adaptive}` + `output_config.effort`; budgets for older models (`options.rs` ~23-86) | Yes (`anthropic.rs:151-162`) |
| `thinking.display` (`updates`) | **Not found** as a typed option in `options.rs` or `completion.rs`. Possibly reachable through raw `additional_params`; not verified | Yes, with its beta header (`anthropic.rs:18-27`, `:151-156`) |
| Thinking round-trip | Yes. Signatures and `redacted_thinking` data are kept (`streaming.rs` ~332-337, ~460-483), through Rig's normalized message model | Yes, and by construction: content blocks are stored and echoed as the raw JSON the API sent (`llm/mod.rs:71-83`) |
| Server-side refusal fallback | Partial. A leading `fallback` block is accepted; a fallback after output began is an error: "unsupported mid-output model fallback" (`streaming.rs` ~318-323) | Yes, including mid-output: declined blocks before the last `fallback` are dropped on echo (`agent.rs:153-173`) |
| Token usage | Yes, including cache read, cache creation and its 5-minute / 1-hour split, thinking tokens, and a cost estimate from the catalog (`streaming.rs` ~73-145) | Yes: input, output, cache creation, cache read; cost table in `cost.rs` |
| Retries | Classification, not a loop: errors carry a retry class and `retry_after` (changelog #2969, #3299); no retry loop found in `rig-core/src/driver.rs`. Retrying is the caller's or `rig-agent`'s job (`ModelTurnAction::Retry`) | Loop with backoff, jitter and `retry-after` on 408 / 409 / 429 / 5xx / in-stream overload (`anthropic.rs:255-279`, `llm/mod.rs:134-147`) |
| Provider coverage | Wide (above) | Anthropic only |
| Loop ownership | `rig-core` alone leaves the loop to us. `rig-agent` owns it (builder, runner, hooks, memory through `rig-memory`) | Ours |
| Dependency weight | `rig-core`: 23 non-optional direct dependencies plus `rig-derive` and `rig-reqwest` by default; `rig-reqwest` pulls `reqwest` 0.13 and `reqwest-middleware` 0.5; the published `Cargo.lock` lists 388 packages (upper bound: it includes dev and optional dependencies). MSRV 1.97.1 | No dependency the workspace does not already have (`reqwest` 0.12, `serde_json`, `tokio`) |
| Compile time | Not measured | Not measured |
| Cadence and stability | 70 versions since 2024-05; 0.40 to 0.47 between 2026-07-11 and 2026-11-20 (a minor every two to three weeks); the first 60 lines of the 0.47.0 changelog carry seven `[**breaking**]` entries; the crate was renamed and split within the year | Changes when the API changes |

### Reading

1. For the one provider in scope, Rig would replace about 950 lines we own and understand with
   a dependency that changes shape every few weeks, and we would lose two behaviours we rely on
   (`display: "updates"` progress notes and mid-output fallback) until they are upstreamed or
   routed through raw parameter overrides.
2. A coding agent lives on the newest API features (the current client already sends two beta
   headers). With an owned client a new feature is a field in `build_body`. With Rig it is either
   a wait for a release or a raw override that bypasses the typed layer we would be paying for.
3. Prompt-cache stability depends on byte-stable requests. Rig knows this (it sorts map keys, per
   its README), but we would be trusting another crate's serializer with our largest cost lever.
   Today cache reads are about 98 % of input tokens in the live check (`docs/crabagent.md:245`).
4. Rig's cache-control handling is better than ours in two respects worth copying as ideas: a
   1-hour TTL on the static prefix with the 5-minute default on the tail, and validating the
   four-marker budget before sending.

**Decision.** No Rig in the first five milestones. Change `LlmClient` from "send, return the full
message" to "send, return a stream of typed events" (needed anyway, section 5), and keep it
provider-neutral at the event level. If a non-Anthropic provider is wanted later, add
`sandcrab-agent-rig` (optional crate or feature) that implements the trait on `rig-core` only,
and accept its MSRV there.

### Contrast: `codex-rs`

OpenAI's `codex-rs` (workspace manifest and `app-server/README.md` on `main`, fetched
2026-12-02) points the same way on both questions: it has no Rig dependency and an owned model
client, and its way of letting other programs drive the agent is an app-server speaking JSON-RPC
(`thread/start`, `turn/start`, notifications such as `thread/started`), with the TUI (`ratatui`)
as one client among others. The Agent Client Protocol (`agentclientprotocol.com`) standardises a
similar surface for editors: JSON-RPC 2.0 over stdio with `initialize`, `session/new`,
`session/load`, `session/prompt`, `session/update` and `session/cancel`. Section 5 borrows that
vocabulary.

## 4. Current state and gap list

### What `crabagent` already has

Read: all of `crates/sandcrab-agent` (about 6 400 lines with tests and fixtures), the public surface of
`sandcrab-sdk`, and `sandcrab-protocol/src/api.rs`.

- **Loop** (`agent.rs:265-446`): prompt, model call, tool calls, results, until `end_turn` or
  `--max-turns` (100). Handles `refusal`, `max_tokens` (with and without a pending tool call)
  and `pause_turn`. Append-only history with three bounded exceptions (image elision, image
  rejection retry, rollback of a rejected turn), each of which strips later thinking blocks.
- **Model layer** (`llm/`): streaming SSE on the Messages API, prompt caching, adaptive
  thinking with `display: "updates"`, server-side refusal fallback, retries. A scripted fake
  (`llm/fake.rs`) drives the tests.
- **Tools**: the 16 `crabd` tools passed through 1:1 from `Sandbox::tool_definitions()` and run
  with `Sandbox::tool_dispatch()` (`sandcrab-protocol/src/tools.rs:132-162`,
  `sandcrab-sdk/src/dispatch.rs:139`): `bash`, `file_read`, `file_write`, `file_edit`,
  `file_delete`, `file_move`, `list_dir`, `glob`, `grep`, `process_start`, `process_poll`,
  `process_stdin`, `process_kill`, `process_list`, `upload`, `download`. All calls of one
  response run concurrently.
- **Mounts at startup**: `--workspace`, `--mount <workspace>:<guest>[:rw|ro]` and
  `--mount-host <host_dir>:<guest>[:ro|rw]` (default `ro`), all repeatable (`cli.rs:213-232`).
  Host directories are registered as workspaces on the fly; nested registrations are refused
  (`session.rs:175`).
- **Sandbox per session**: spawned at start on an explicit `--backend`, destroyed on exit,
  Ctrl-C, SIGTERM / SIGHUP / SIGQUIT and panic. Ports published with `--port`.
- **Interrupt**: Ctrl-C cancels the model call or aborts the running tool futures; the REPL
  survives.
- **Record**: JSONL transcript of requests, responses and tool calls; token and cost summary.
- **Front end**: a `rustyline` REPL with five slash commands, and `-p` one-shot.

So the issue's "directories mounted at startup from the CLI" exists today; what is missing there
is ergonomics, not capability.

### What the agent can call but does not use

- `Sandbox::spawn(ProcessSpec)` / `Process` (`sandcrab-sdk/src/process.rs`): streamed output,
  stdin, `cancel(grace)`, output caps, limits. The LLM-facing `bash` and `process_*` tools are
  the shell-string interface; this is the programmatic one.
- `Sandbox::set_ttl` and labels (`sandbox.rs:143-149`), `Sandcrab::destroy_by_label`,
  `reap_orphans` (`lib.rs:541`, `:610`): the pieces for idle teardown and crash clean-up.
- `WorkspaceClient` file operations between turns (`workspace.rs:67-127`).
- `fs_identity`, `forward_stats`, `serve_forwards`.

The server API (`sandcrab server`, API 1.0) is **not** a route for the agent's tools: it offers
`sandbox.*`, `process.spawn` and forwards, and "a pass-through for the LLM tools" is listed as
not in the API yet (`docs/design/server-and-sdk.md:646`). The agent therefore keeps embedding
`sandcrab-sdk`, as it does today.

### Gaps against a daily driver

Ordered by how much they block daily Node / TypeScript work.

1. **No session resume.** The transcript is a log, not a store. Closing the terminal loses the
   conversation.
2. **No machine interface.** `Ui` prints to stdout and is threaded through the loop
   (`agent.rs:184`, `:296`). There is no event stream another program can consume and no way to
   send a prompt except the REPL and `-p`.
3. **Host `node_modules` do not fit a Linux guest.** A repository mounted from macOS carries
   native packages (esbuild, swc, rollup and similar) built for the host. The guest needs its
   own `node_modules`, and installing over virtio-fs is the slowest path we have (`call.grep`
   p50 92 ms on libkrun virtio-fs against 14 ms on a Firecracker block volume,
   `docs/bench/results/20261125T014108Z-kvm-dedicated.json`, `20261124T183907Z-kvm-dedicated.json`).
   This needs a designed answer (an overlay or a managed volume mounted over `node_modules`),
   and it is the largest practical risk for the stated workload.
4. **No context management.** No compaction, no tool-result clearing, no tracking of prompt
   size against the window. Every current model has a 1M-token window, so sessions will not hit
   a wall soon, but cost and latency grow without bound.
5. **Cache breakpoints are minimal.** One marker on the system prompt plus automatic caching.
   The API looks back at most 20 blocks from a breakpoint for an earlier cache entry, so a step
   that adds 20 or more blocks (a wide fan-out of parallel tool results) misses the cache
   entirely. The default TTL is 5 minutes, so a pause longer than that re-writes the whole
   prefix.
6. **Tools wait for the whole response.** `LlmClient::send` returns only when the message is
   complete (`llm/mod.rs:184-187`), so no tool starts before `message_stop`, even though tool
   input is streamed eagerly.
7. **Cancellation may not reach the guest.** An interrupt aborts the host-side future
   (`agent.rs:580-583`). Whether `crabd` then kills the running `bash` process group or lets it
   run to its timeout was not verified.
8. **No project instructions.** `AGENTS.md` / `CLAUDE.md` of a mounted repository are not
   loaded. No skills, no model switch in a session, no steering or queued input during a turn.
9. **No git or network credentials story.** The sandbox has no SSH agent and no tokens; pushing
   and private registry access need the secret-injection proxy (Phase 3) or a host-side step.
10. **Sandbox lifetime is the process lifetime.** No idle teardown, no lazy respawn, no
    clean-up of sandboxes left by a crashed agent.
11. **Plain line UI.** No markdown rendering, no diff view, no status line.
12. **Model habits.** In the live check `bash` was 160 of 188 calls: the model prefers heredocs
    and `sed -i` to `file_write` / `file_edit` (`docs/crabagent.md:257-258`). Tool descriptions
    and the system prompt need tuning before parallel read-only execution pays off.
13. **No sub-agents, no MCP, no web fetch tool, no language-server diagnostics.** None blocks a
    first daily-driver version.
14. **Known backend limit**: libkrun on x86_64 boots at most 4 mount devices, which caps
    "several repositories" there.

## 5. Proposed architecture

### Crates and boundaries

| Crate | Role | Depends on |
| --- | --- | --- |
| `sandcrab-agent-protocol` (new) | Agent API types: operations, events, JSON-RPC method params and results, JSON Schema export. The TypeScript client is generated from its snapshot, as for the server API | `serde`, `schemars`. Nothing else |
| `sandcrab-agent` (existing, becomes the engine library) | Session engine: loop, model layer (`llm`), context, tool router, session store, sandbox lifecycle. No terminal code, no `clap` | `sandcrab-sdk` (no backend feature of its own), `sandcrab-agent-protocol`, `reqwest`, `tokio` |
| `crabagent` binary (stays in `sandcrab-agent` behind a `cli` feature, or moves to `sandcrab-agent-cli`) | Front ends: REPL / one-shot, `rpc` mode. Backend selection | the engine, `clap`, `rustyline`; backends through `sandcrab-sdk` features exactly as today |

Invariants kept: every tool goes through `crabd` by way of `sandcrab-sdk` (`tool_dispatch`, and
`Process` for streamed runs); no backend crate is named anywhere in the agent; the backend is
always chosen explicitly (`--backend`, `SANDCRAB_BACKEND`, or an explicit `backend =` line in a
config file) and a missing prerequisite is an error, never a fallback; `sandcrab-protocol` is
not touched (the agent API is a different layer and gets its own crate).

### The engine

One task per session owns the history and the sandbox handle. Front ends never call into it;
they exchange messages with it:

- **Operations in** (`mpsc`): `Prompt { content }`, `Steer { content }` (queued, delivered with
  the next tool results), `Cancel`, `Compact`, `SetModel`, `Close`.
- **Events out** (`mpsc`, ordered, each with a session id and a sequence number):
  `TurnStarted`, `TextDelta`, `ThinkingDelta`, `ToolCallStarted { id, name, input }`,
  `ToolCallOutput { id, chunk }` (streamed runs only), `ToolCallFinished { id, result, ms }`,
  `Usage`, `Retry`, `Compacted`, `SandboxState { starting | ready | lost | restarted }`,
  `TurnFinished { outcome, usage, timings }`.

The REPL renders events. The RPC front end serialises them. Tests assert on them. This removes
`Ui` from the loop (gap 2) and is the same split that `codex-rs` and jcode use.

### Model layer

- `LlmClient::send` becomes a stream of events: block start, deltas, **block stop with the
  finished block**, message stop with stop reason and usage, retry notices. The accumulator
  stays as is and still produces the verbatim content array for history.
- Anthropic client as today, plus: an HTTP/2 connection opened at startup in parallel with the
  sandbox spawn (so the first request skips the handshake); the serialised bytes of the stable
  request prefix kept between steps instead of re-serialising the whole history; a 1-hour TTL
  option for the static prefix.
- Retries stay in the client. A stream that fails after tools have started is not retried
  blindly: the engine decides (the early-started tools are read-only, so a retry is safe).

### Context strategy

1. **Stable prefix.** Order is tools, system, messages. Tools are sorted and fixed for the
   session. The system prompt holds nothing that changes during a session: no clock, no port
   addresses. Session facts that are only known after spawn (host port mapping) and project
   instruction files go into the first user message.
2. **Fixed thinking configuration and effort per session.** Changing either invalidates the
   message cache (Anthropic prompt-caching documentation, "What invalidates the cache").
3. **Breakpoints.** Explicit marker on the system block (optionally 1-hour TTL); automatic
   top-level caching for the moving tail, as today; one more explicit marker on the last block
   of the previous step whenever the current step added 15 or more blocks, to stay inside the
   20-block lookback (jcode keeps a sliding pair on the last two assistant messages for the
   same reason). Count markers before sending (budget is four).
4. **Cache-miss detection.** After every response compare `cache_read_input_tokens` with the
   prompt size of the previous request; log an event when a hit was expected and did not
   happen. This is the regression test for everything above.
5. **Append-only history.** The only rewrites are the three that exist today and compaction.
6. **Compaction.** Trigger on a configurable prompt-token threshold (start at 200k: a cost and
   latency choice, not a window limit). Use the API's compaction first (on-demand, beta header
   `compact-2026-09-04`, with the "keep recent turns" and "in the background" variants so the
   session does not pause), and write an owned summariser call only if that proves unusable.
   A compaction is one store record and one cache rewrite.
7. **Large results.** `crabd` already bounds tool output. Add a per-result cap in the engine;
   over the cap, write the full output to a file in the sandbox and return the head, the tail
   and the path.
8. **Memory.** Project instruction files read from the read-write mounts through `file_read`
   at session start. No embedding store.

### Tool execution

- **Classification.** Read-only: `file_read`, `list_dir`, `glob`, `grep`, `process_poll`,
  `process_list`, `download`. Everything else mutates.
- **Scheduling.** Read-only calls run in parallel and may start at their block stop, before the
  message ends. Mutating calls start only after `message_stop` with `stop_reason: tool_use`
  (a refusal or `max_tokens` cancels them, as today), and run in call order relative to each
  other. Results always go back in one user message in call order. Neither jcode nor today's
  `crabagent` starts a tool before the stream ends, so the gain is unmeasured (section 6).
- **Long calls.** A `bash` call still running after a threshold is handed to the existing
  `process_*` tools instead of blocking the turn (jcode does this at 3 s); decide the threshold
  from use.
- **Cancellation.** One cancellation token per turn. On `Cancel`: drop the model stream, stop
  starting tools, cancel running ones in the guest. If dropping a `tool_dispatch` future does
  not kill the guest process (gap 7), run the agent's `bash` through `Sandbox::spawn` +
  `Process::cancel`, which exists and kills the tree; that also gives streamed output for
  `ToolCallOutput`. Both paths are `crabd`.
- **Sandbox loss.** Unchanged: a fatal tool error ends the turn with `SandboxLost`; the engine
  may respawn (below) and says so to the model.

### Session store

- `<state root>/agent/sessions/<session id>.jsonl`, append-only, one record per line:
  `session` (model, template, backend, mounts, cwd, network), `message` (the exact API message,
  thinking signatures included), `tool` (timing, sizes), `usage`, `compaction`, `timings`,
  `end`. Written at each message, flushed at turn end. A small `index.json` for listing.
- Resume (`--resume <id>`, `--continue`): replay the file into history, spawn a new sandbox
  with the recorded mounts, and add one user note that the sandbox is new (background processes
  and files outside the mounts are gone; workspaces are intact).
- The existing `Transcript` becomes this store; `media::redact_images` already keeps image
  bytes out of the log, and the store needs the opposite decision for resume (keep a path
  reference and re-read the image, or drop images on resume). Decide in the milestone.

### Front ends

**Interactive CLI.**

```
crabagent --backend libkrun --rw ~/code/app --rw ~/code/lib --ro ~/code/design-system
```

- `--rw <host_dir>[:<guest_path>]` and `--ro <host_dir>[:<guest_path>]`, repeatable; sugar over
  today's `--mount-host`. Default guest path `/work/<basename>`. The first `--rw` is the working
  directory unless `--cwd` says otherwise. `--mount` and `--mount-host` stay.
- `--resume`, `--continue`, `-p`, `--model`, `--effort`, `--network`, `--port`, `--template` as
  today. A config file may set defaults, including `backend`.
- Each mount is printed with its mode before the first prompt, next to the existing backend
  capability line.

**JSON-RPC.** `crabagent rpc` speaks JSON-RPC 2.0 over stdio, one JSON object per line.
`crabagent rpc --listen <socket>` serves the same protocol on a Unix socket (mode 0600, peer
uid check as in `sandcrab-server`) and may hold several sessions.

| Method | Direction | Purpose |
| --- | --- | --- |
| `initialize` | request | Versions, client info; returns agent capabilities and the backend's `BackendCapabilities` |
| `session/new` | request | `{ mounts: [{ host, guest, mode }], template, network, ports, cwd, model, effort }`; returns the session id and sandbox info |
| `session/load` | request | Resume a stored session |
| `session/prompt` | request | Starts a turn; the response arrives at turn end with outcome, usage and timings |
| `session/update` | notification, agent to client | The engine events listed above |
| `session/cancel` | notification | Cancel the running turn |
| `session/steer` | notification | Queue input for the running turn |
| `session/close` | request | Destroy the sandbox, close the store |
| `session/list` | request | Stored sessions |

The names follow the Agent Client Protocol on purpose. Whether to be conformant with ACP (so
editors can drive `crabagent` unchanged) or only shaped like it is a decision for the RPC
milestone; conformance constrains field names, not architecture. There is no permission
request method in the first version: the sandbox and the mount modes are the permission model,
and the client chose them in `session/new`.

### Sandbox per session

- **Create.** At `session/new` (or CLI start), in parallel with the API connection warm-up and
  the session store. The first model request does not wait for the sandbox: nothing needs it
  until the first tool call, and the measured warm `spawn_ready` (159 ms on `mac-m2` libkrun,
  428 ms libkrun / 737 ms Firecracker / 1 644 ms Docker on `kvm-dedicated`) is below a typical
  time to first tool call. Mount validation (paths exist, no nesting, mode) happens before, so
  errors are immediate. Label the sandbox `agent.session=<id>`.
- **Keep warm.** The sandbox lives as long as the session is open, so `tsc --watch`, dev
  servers and installed dependencies persist between turns. An idle TTL (`Sandbox::set_ttl`,
  refreshed at every turn, default 30 minutes, 0 = never) tears it down; the next tool call
  respawns it with the same mounts and the engine tells the model what was lost. No pre-booted
  pool: mounts are fixed at spawn and no backend reports snapshots today.
- **Tear down.** On `session/close`, process exit and terminating signals (existing code). At
  startup, reap sandboxes carrying an `agent.session` label whose owner process is gone
  (`reap_orphans` / `destroy_by_label`), because a TTL held by a dead process enforces nothing.

## 6. Performance budget

Numbers marked "measured" come from this repository's bench results; the rest are targets.

| Metric | Definition | Budget | Basis |
| --- | --- | --- | --- |
| Process start to prompt | `exec` to the REPL accepting input, or to the `initialize` response | 50 ms | Target. The sandbox is not on this path |
| Cold start with a sandbox | `exec` to sandbox ready, warm template, two mounts | 300 ms `mac-m2` libkrun; 600 ms libkrun, 900 ms Firecracker, 2.0 s Docker on Linux | Measured `spawn_ready` p50 159 / 428 / 737 / 1 644 ms plus about 150 ms for the harness |
| Harness time to first token | Prompt submitted to request bytes written, plus first SSE byte received to first event emitted | 5 ms at a 200k-token history | Target. Model latency is reported separately as `model_ttft` and is not ours to budget |
| Tool round trip | Tool block complete to result ready, `bash echo` | 5 ms p50 | Measured `call.bash_echo` p50 2.0 ms libkrun, 2.6 ms Docker and Firecracker (`kvm-dedicated`) |
| Harness overhead per step | Step wall time minus model stream time minus tool time | 10 ms | Target |
| Early dispatch gain | `message_stop` minus the first read-only tool start | Report only | Shows what streaming tool execution buys |
| Cache hit ratio | Cache-read tokens over prompt tokens, per session | 95 % and above | Live check reached about 98 % |
| Idle memory | Resident set of `crabagent`, one idle session, VMM helper excluded | 30 MB | Target |

How to measure:

1. **Timing marks in the engine**, always on, written to the session store and returned in
   `TurnFinished`: `submit`, `request_sent`, `first_byte`, `first_token`, each
   `tool_block_stop`, `tool_start`, `tool_end`, `message_stop`, `turn_end`, plus the sandbox
   `TimingMarks` the SDK already exposes (`sandbox.rs:121`).
2. **A replay model server** for numbers that must not depend on the API: a loopback HTTP
   server that replays recorded SSE fixtures (`crates/sandcrab-agent/tests/fixtures/`) with
   fixed delays. Harness time to first token, per-step overhead and early dispatch gain come
   from here, with no API key and no variance from the model.
3. **A `sandcrab-bench` scenario** next to the existing `agent-turn` (`docs/bench/README.md:148`)
   that runs the replay server against a real sandbox per backend. Smoke tier for
   revalidation; Standard for before / after numbers.
4. **Real time to first token** needs an API key: twenty short prompts per model with a warm
   and a cold connection, reported as `model_ttft` p50 / p95.
5. `hyperfine 'crabagent --version'` and a `--timings` start-up line for process start.

## 7. Milestones

| # | Milestone | Contents | Size |
| --- | --- | --- | --- |
| 1 | Engine with an event stream | Session task with operations and events; `LlmClient` as an event stream; `Ui` out of the loop, REPL rebuilt on events; timing marks; `--rw` / `--ro`. No behaviour change otherwise | 4 days |
| 2 | Session store and resume | Append-only store replacing the transcript; `--resume`, `--continue`; project instruction files loaded at start | 3 days |
| 3 | JSON-RPC mode | `sandcrab-agent-protocol` with schema snapshot; `crabagent rpc` on stdio; a TypeScript end-to-end test that creates a session with mounts, prompts, receives updates and cancels; then the Unix socket | 5 days |
| 4 | Context | Breakpoint hardening and cache-miss detection; 1-hour TTL option; compaction; large-result spill; replay server and the bench scenario | 5 days |
| 5 | Tool execution and sandbox lifetime | Read-only classification and early dispatch; cancellation that reaches the guest; lazy spawn, idle TTL, respawn, orphan reaping; a `node_modules` strategy for host mounts | 6 days |
| 6 | Daily-driver surface | Steering; richer terminal UI (decide on `ratatui` after two weeks of use); sub-agents as extra sessions; browser checks through the `render` template | 2 weeks |

Milestones 1 to 3 give the owner what the issue asks for first: mounts from the CLI, sessions
that survive, and a program-drivable agent. Milestone 5's `node_modules` item should be pulled
forward if the first week of real use on a macOS host shows it blocks work.

## 8. What was not verified

- **No prototype, no measurements made by this spike.** Every latency in section 6 is either
  from existing bench results or a target. No model API key was assumed, so time to first
  token through either model layer was not measured.
- **Rig compile time and the real size of its dependency tree** in this workspace. 388 is the
  package count of the published lockfile, an upper bound.
- **Rig and `thinking.display`**: not found as a typed option; whether raw `additional_params`
  can set it was not tested. Rig was read through the docs.rs source browser, not built; line
  numbers are approximate.
- **Whether an aborted `tool_dispatch` kills the guest process** (gap 7). This decides how
  cancellation is built in milestone 5.
- **The `node_modules` problem** is stated from how native packages work, not reproduced here.
  File watching (inotify) over virtio-fs was not tested either.
- **API compaction** (`compact-2026-09-04`) and tool-result clearing were read in the
  documentation, not called. Their interaction with preserved thinking on the 5.x models needs
  a test before milestone 4 commits to them.
- **ACP conformance** was judged from the protocol overview page only.
- **`codex-rs`** was checked only through its workspace manifest and app-server README.
- jcode: see the list at the end of section 2.

## Sources

- jcode: `https://github.com/1jehuang/jcode`, commit `a81521549acc8dd9d92e2c42983f4df16837a898`.
- Rig: `https://crates.io/api/v1/crates/rig-core`, `https://crates.io/api/v1/crates/rig-agent`,
  `https://docs.rs/crate/rig-core/0.47.2/source/` (`Cargo.toml`, `README.md`, `CHANGELOG.md`,
  `src/lib.rs`, `src/driver.rs`, `src/providers/anthropic/{mod,options,completion,streaming,wire}.rs`,
  `src/streaming/event.rs`), `https://docs.rs/crate/rig-agent/0.47.2/source/`
  (`Cargo.toml`, `src/lib.rs`, `src/agent/{mod,engine,hook}.rs`, `src/run/batch.rs`),
  `rig-reqwest` and `rig-http` manifests.
- Anthropic: `https://platform.claude.com/docs/en/build-with-claude/prompt-caching`,
  `.../adaptive-thinking`, `.../compaction`, `.../context-editing`,
  `https://platform.claude.com/docs/en/about-claude/models/overview` (model ids
  `claude-fable-5-2`, `claude-opus-5-5`, `claude-sonnet-5-5`, `claude-haiku-5-5`; 1M context,
  128K output; minimum cacheable prefix 512 tokens on Fable 5.2, Opus 5.5 and Sonnet 5.5).
- `codex-rs`: `https://github.com/openai/codex` (`codex-rs/Cargo.toml`,
  `codex-rs/app-server/README.md`).
- ACP: `https://agentclientprotocol.com/protocol/overview`.
- This repository: `crates/sandcrab-agent`, `crates/sandcrab-sdk`, `crates/sandcrab-protocol/src/api.rs`,
  `docs/crabagent.md`, `docs/design/server-and-sdk.md`, `docs/bench/results/`,
  `docs/reviews/bench-tldr-review.md`.
