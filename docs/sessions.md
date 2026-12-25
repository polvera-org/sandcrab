# Sessions: lifecycle, survival and context

A Sandcrab agent session is one ordered conversation with its usage, tools and context policy.
In `sandcrab-agent` it runs as one task per session: front ends send operations and read ordered
events, and the task owns the history, the tool executor (the sandbox) and the one journal
writer. The same engine runs behind the `crab` command (REPL and one-shot), `crab acp`,
`crab serve` and an application using `AgentBuilder`.

This guide covers the implementation in 0.5.2 and later. Background compaction and observational session memory are
[proposals](#background-flush-shipped-and-background-compaction-proposed), labelled as such
where they appear. The as-built port design is [agent ports](design/agent-ports.md); the
command reference is [crab.md](crab.md).

## One turn

A turn is one prompt and everything the model and the tools do before the engine reports it
finished. `TurnFinished` is the terminal event of a turn; `Closed` is the terminal event of the
session.

~~~text
prompt -> history -> prepare -> model -> usage -> journal (assistant)
                                     |                 |
                                     v                 v
                              tool calls (parallel)  results -> journal -> ack
                                     |
                              next request ... or turn record -> TurnFinished
~~~

1. **Prompt.** The front end sends `Op::Prompt`. A prompt sent while a turn is running is
   rejected with an error event. The session appends the user message to the history. On the
   first message of a conversation it also carries the preamble (project instruction files, the
   skill index) as leading blocks; pending prompt notes (a resume's sandbox note, changed
   skills) go in front of the next prompt the same way. Both are blocks of the user message,
   not the system prompt, so the system prompt and the cached prefix do not move
   ([`push_prompt`](../crates/sandcrab-agent/src/engine/turn.rs)).

2. **Prepare.** Before each request the session checks the prompt's budget (retries, wall time,
   tokens, cost), then asks the context provider to prepare the request. The provider may send
   the history as it is, return an outgoing-only view, ask for compaction, or report that
   nothing can fit. When the tools then run, their result caps are sized from the room left.

3. **Model request.** `LlmClient::send` streams one response. Block and delta events are
   forwarded as they arrive; a retryable failure emits `Retry`, and the failed attempt's output
   is void. The stream is dropped on cancel: nothing of that response enters the history.

4. **Usage.** The response is appended to the history, then accounted: session totals per
   served model, the running turn's budget, the context meter. A `Usage` event carries the
   provider's counts and how full the window is with them. Cost is the cost the server reported
   when there is one, else a list price; a model with neither has no enforceable cost cap.

5. **Journal.** After the assistant message the session writes a `step` record: the change
   since the last record (`base` + `messages`) and the running totals. This is before any tool
   runs, so a process killed here resumes with the model's message, and its open calls are
   answered as interrupted.

6. **Tools.** Calls of one response run concurrently. Deferred tools are resolved through the
   catalog (`tool_search`, `tool_call`); caller tools are announced with `ToolCallWaiting` and
   wait for `Op::ToolResult` (300 s default); executor tools go to the sandbox. A round that
   needs the sandbox waits for it here, not before the model request. Results are capped,
   emitted as `ToolCallFinished`, and returned to the model as one user message in call order.

7. **Step acknowledgement.** The turn hands the completed step to the session task through a
   bounded queue (capacity 8) and waits for the acknowledgement before its next model request.
   The session task is the one writer: it appends the record and requests the background flush.
   A hard cancel drops the queue and cancels pending acknowledgements; the turn goes on and the
   turn record writes what is left.

8. **Steers.** A user message sent during the turn (`Op::Steer`) waits for the end of the step.
   If the turn goes on, it follows the tool results; if the model gave its last answer, the
   turn goes on with it. The sender is told `Taken` then. When no request can follow (a cancel,
   a failure, the turn limit, a used-up budget), or when it is blank, it stays out of the
   history and the sender is told `NotTaken`. A taken message is written with the record of the
   step it followed, before the next model request.

9. **Next step or end.** The loop goes on until the model ends its turn, refuses, is cut at
   `max_tokens`, reaches the turn limit, repeats itself, loses the sandbox, hits a budget cap or
   has a conversation that cannot fit. The outcomes are `TurnOutcome`: `done`, `max_turns`,
   `refused`, `interrupted`, `sandbox_lost`, `failed`, `context_full`, `budget_exceeded`,
   `loop_detected`.

10. **Turn record and terminal event.** The turn is closed in the journal as one `turn` record
   (anything the steps did not write, the outcome, usage, totals, timing marks), followed by
   `fdatasync`. Only then is `TurnFinished` emitted, with the turn's usage, timings, `in_flight`
   (a cancelled turn) and the failure class.

### Cancellation

`Op::Cancel` during a turn fires the turn's cancel token:

- **A model request** is dropped. Partial text already streamed is void; nothing of that
  response is kept in the history.
- **Tool calls** are told to stop where they run. `bash` stops its whole process tree in the
  guest (it is the tool the executor can interrupt); other calls run to their end.
- The turn **waits `cancel_wait`** (2 s by default, `DEFAULT_CANCEL_WAIT`) for running calls to
  stop and return. A call that returns in time is recorded, with what it returned (a stopped
  `bash` returns its partial output, marked cancelled).
- Calls that do not return are **dropped and answered** as `interrupted`: `ABANDONED` (they ran
  and their effects are unknown) or `NOT_STARTED` (they never began). Their ids are listed as
  `unconfirmed` in `InFlight::Tools`.
- A **second `Cancel`**, or `Close`, stops waiting at once. `Close` also ends the session.
- The turn ends as `interrupted` and commits like any turn: what completed stays in the history
  and the journal. `InFlight` says whether it was a model request or a round of tools.
- `Cancel` between turns does nothing.

### Lazy execution

With a lazy executor (`SandboxExecutor::lazy`, which the builder's `sandbox(spawner)` creates),
no sandbox is started when the session opens. The first round with a call that needs the sandbox
waits for it, starts it, and emits `SandboxReady` inside that turn. Rounds of caller tools or
host-answered tools (MCP) neither wait for nor start it. An eager executor reports
`SandboxReady` or `SandboxFailed` at startup instead.

Between turns, `crab serve` may stop an idle sandbox (300 s by default,
`--sandbox-idle-timeout-secs`): the session emits `SandboxStopped` with reason `idle`, the next
prompt carries the idle-restart note, and the next call starts a fresh sandbox
([`IDLE_RESTART_NOTE`](../crates/sandcrab-agent/src/engine/mod.rs)). Processes started earlier
and everything outside the mounts are then gone; the mounted directories are as they were left.
Closing the session destroys the sandbox in bounded time (`close_wait`, 4 s default) and emits
`Closed` with the sandbox id, or with the destroy error.

## Session storage

A session is stored, or not, by one choice at open: `EngineConfig::store`
([`SessionStorage`](../crates/sandcrab-agent/src/engine/mod.rs)).

| Kind | How it is selected | Where the journal is | Notes |
| --- | --- | --- | --- |
| Unsaved | The default of `AgentBuilder`; `EngineConfig.store` is `None` | Nowhere | The history lives in the engine task only |
| Memory-backed | `session_store(Arc::new(MemorySessionStore::new()))` | In the store object, in this process | Same replay and recovery rules as the file store; for tests and for proving the boundary |
| File-backed | `file_store(root)`; `crab`'s default under `<state root>/agent/sessions` | `<id>.jsonl`, beside it `<id>.events` and `<id>.meta.json` | Survives process exit; one process per session |
| Host-owned | `host_owned` with `sessions`, and no store (the builder refuses both); `crab --host-owned sessions` | In the host's own storage | Sandcrab writes no journal and no events file |

`<state root>` is `$SANDCRAB_HOME`, else `~/.sandcrab`. The sessions directory is `0700` and its
files `0600`.

A file-backed journal holds the exact API messages (thinking blocks with their signatures,
images with their bytes) as JSON lines, one record per line, format version 2 (version 1
journals are read and continued):

- `session`: the header, always first: id, model, provider and base URL, system prompt, and the
  `SessionSpec` a resume needs to rebuild the sandbox (template, backend, mounts, ports, cwd).
- `step`: written during a turn whenever the history reaches a state worth keeping: after every
  assistant message and every round of tool results, and after a compaction (with its reason,
  method and tokens before and after). It is `base` + `messages`: keep the first `base`
  messages, replace the rest.
- `turn`: once per user turn, at its end, with the outcome, the turn's usage, the session
  totals and the timing marks.
- `reset`, `spec`, `title`, `end`: the conversation was forgotten, resumed with another spec,
  titled, or closed.

The events are kept apart, in `<id>.events`: one JSON line per engine event in `seq` order, a
resumed session continuing the numbering. The `<id>.meta.json` sidecar is a bounded listing
cache; the journal stays authoritative.

**Durability.** A `step` record is one `write`, which is what survives the death of the process,
and its `fdatasync` runs off the engine's task at most every 250 ms (`SYNC_INTERVAL`). `turn`,
`reset`, `spec`, `title` and `end` records are synced before the engine goes on. A power cut can
therefore cost the last step or two of a running turn, never a finished turn. An incomplete last
line is dropped when the journal loads; a complete line that does not parse is refused as damage,
not cut off.

**Sensitivity.** A journal holds everything the model saw and wrote, image bytes and file
contents included. Treat it as sensitive and scan it before sharing it.

`Op::Reset` forgets the conversation (a `reset` record) and keeps the sandbox; a later resume
starts empty. `crab sessions list`, `title` and `delete` manage stored sessions; a session another
process has open is refused, and `delete` removes its journal, events and summary
([crab.md](crab.md#sessions-and-resume)).

## What survives

The lifecycle columns mean:

- **Close**: `Op::Close`, or dropping the last `EngineHandle`. The sandbox is destroyed and
  `Closed` is emitted.
- **Restart**: the process exits or is killed, and a new process opens what was stored.
- **Resume**: `Agent::resume(id, authorize_resume(id))` in Rust, or `crab --resume` /
  `crab --continue`. The journal is replayed into a new sandbox with the stored mounts.
- **New session**: `Agent::start` or a new `crab` run. It starts with an empty history.

### The conversation

| Kind | History after close | History after restart | History at resume | History of a new session | Active request view |
| --- | --- | --- | --- | --- | --- |
| Unsaved | The history is gone with the engine task (read it before with `Op::History` if the host needs it) | Gone | Not possible: no store to resume from | Empty | Never stored |
| Memory-backed | The journal stays in the store object; a host that keeps the store can resume it in this process | Gone | In this process only | Empty | Never stored |
| File-backed | The journal stays on disk (an `end` record is written after the pending flush) | Survives, including the completed steps of a killed process (its open calls are answered as interrupted on resume) | Replays the history, the usage totals and the turn count; a recorded compaction replays without asking the model again | Empty, with a new id | Never stored |
| Host-owned | Sandcrab writes and keeps nothing; the host keeps what it kept | Whatever the host stored | Not through Sandcrab: `Agent::resume` needs a store, and `crab --resume` / `--continue` are refused with host-owned sessions | Empty | Never stored |

The **active request view** is the `Prepared::View` a context provider may return for one
request: an outgoing-only view of that request. It is never written to the canonical history or
the journal, and it changes neither what tools run nor what the user messages say
([context port](../crates/sandcrab-agent/src/ports/context.rs)). It is gone after the request; a
resume has only the canonical history.

In `crab serve`, a live file-backed session (the default) is closed after 300 s without a turn
by default (`--session-idle-timeout-secs`), and the next request resumes it from its journal.
With host-owned sessions the design note records that sessions exist in memory for the daemon's
lifetime only ([host mode](design/host-mode.md)).

### Everything else

These do not depend on how the session is stored.

| What | Close | Restart | Resume | New session |
| --- | --- | --- | --- | --- |
| Workspace files | Remain: workspaces and host mounts are host-side and outlive the sandbox; the sandbox's own filesystem outside them is destroyed | Remain | Mounted again from the stored spec, as they were left (unless changed from outside) | Unchanged if the same workspace is mounted; a new workspace is separate |
| Live processes | Destroyed with the sandbox | Gone | Gone: the resume note tells the model that processes started earlier and everything outside the mounts are gone | A new sandbox; nothing carries over |
| Memory | External provider; Sandcrab keeps no long-term store | Provider-owned | Nothing is recalled automatically; recall receipts in the replayed history are there, but the evidence they named expires (60 s) and needs a fresh lookup | Nothing is inherited: no automatic cross-session recall |
| Knowledge | External read-only source; the session writes nothing to it | Same | Same; a fresh read is needed | Same |

Two more lifecycle facts:

- Within a running session, live processes and the sandbox stay between turns. They end at
  close, at an idle stop (`crab serve`), at a backend exit, or when the process dies.
- A **new session** starts with an empty history and a new id, even on the same workspace and
  with the same providers. Memory and knowledge are scoped reads the host hands it; Sandcrab
  does not carry anything from one session into another on its own.

This is the lifecycle the offline builder example intends: it uses a memory-backed store, so its
resume works in the same process, and its store must not be described as surviving a process
exit.

## Context budget

Every request carries the fixed prefix (system prompt and tool definitions), the history (and
sometimes a view), and the tool results of the round. The session also has limits on what one
prompt may spend and on how much of the window it may fill. Units below are tokens unless a
byte count is given.

### Stable prefix and history

The prefix is fixed for the session: the system prompt and the tool definitions are built once
and are the cached part of every request. Everything that changes per conversation is kept out
of it:

- The project instruction block and the skill index are blocks of the **first user message**,
  not of the system prompt. On resume the stored index stays as it is, and what changed since
  arrives as a prompt note.
- Preamble is added only when the history is empty (start, and after a reset).
- Prompt notes (a resume's sandbox note, an idle restart, skill changes) are blocks in front of
  the next user message, once.
- The history is append-only, so the prefix and the earlier messages stay byte-stable. There are
  four bounded exceptions, each keeping the history sendable: compaction, image elision (past 8
  images in history, the oldest are elided down to 4), recovery from an image the API rejected,
  and rollback of a turn the API rejected outright. Every edit of an earlier message also strips
  the thinking blocks after it, because a model with preserved thinking rejects them.

### Deferred tool discovery

Tools a session may need but not always uses are behind a fixed `tool_search` / `tool_call`
pair instead of being in the prefix: MCP tools, the SDK's process and transfer tools, and
anything an application registers as deferred ([catalog](../crates/sandcrab-agent/src/catalog.rs)).
The core file, search and shell tools stay direct. `tool_search` returns matching definitions
(with a limit of 1 to 20, default 5), and `tool_call` runs one by name with validated arguments.
This keeps the number of MCP tools from growing the fixed prefix; it does not remove the round
trip of a search or the tokens of the schemas a search returns.

### Window, reserve and trigger

- **Window**: the operator's `--context-window` if set, else what the provider states, else a
  family table (`claude-*` 200k, `gpt-5*` 272k, `gpt-4.1*` / `o3*` / `o4*` 200k, `gpt-4*` /
  `deepseek*` / `kimi*` 128k), else 128k; never below 8k. If a provider refuses a request as too
  long, the session uses that request's size as the window for that model from then on.
- **Output reserve**: 20,000 tokens by default (`--context-reserve`), at most half the window.
  The conversation may use the window minus the reserve.
- **Compaction trigger**: 40% of that usable window by default (`--compact-at`), so 72k tokens
  of a 200k window. `--compact-at 0` turns automatic compaction off; a provider overflow still
  compacts once. A compaction keeps recent messages verbatim up to 25% of the threshold
  (`keep_recent_pct`; 18k tokens with the defaults).
- **Meter**: after each response the provider's own count (all prompt tokens, cached ones
  included, plus the answer) is the conversation size; what is appended since is estimated at 3
  bytes per token. Before the first answer, and after a rewrite, it is all an estimate.

### Result caps

The results of one round together may take a twelfth of the room the conversation has left in
the usable window, counted at 2 bytes per token (logs and numbers are denser than prose), shared
evenly among the round's calls. One result never takes more than 96 KiB (`--max-result-bytes`)
and is never cut below 2 KiB. It applies to every tool: MCP tools, caller answers and local
`tool_search` results included. A cut result keeps its start and its end around a marker that
says how many bytes were left out and how to ask that tool for less; a result that is large
without large strings is replaced by a note and the start of its JSON instead.

On a 200k window this is about 29 KiB for one call at the start of a session, 13 KiB when the
conversation takes 100k tokens (half the window), about 18 KiB at the 40% compaction threshold
and the 2 KiB floor once the usable window is full (arithmetic from the formula, not a
measurement). The room is measured to the usable window and not to the compaction threshold, so
a long conversation still reaches its threshold: caps sized to the threshold shrink towards the
floor as the conversation nears it, it creeps up without being compacted, and every later request
resends the long history (the context cap test records 9.28M tokens sent on the bench's 50-prompt
session that way, 7.99M with the earlier fixed caps and 7.64M as it is now; a source comment, not
a published report).

### Compaction: stub, summary, drop

At a trigger the session compacts before the request ([`compact.rs`](../crates/sandcrab-agent/src/engine/compact.rs)):

1. **Stub.** Bulky old tool results are replaced by short stubs that keep the calls, the result
   ids and their place. If that frees enough room, no summary is asked for.
2. **Summary.** If stubbing falls short, the model summarises the older part from the original
   history, using the session's own system prompt and tools so the request can reuse the warm
   prefix. The summary request is followed by a fixed prompt asking for the task, decisions,
   files, commands, state, progress and instructions in force. The harness keeps the project
   instructions block first, carries bounded excerpts of the user's own messages, and keeps
   the recent messages that fit the keep budget, with each call kept together with its results.
3. **Drop.** If the summary still does not make enough room, the oldest rounds are dropped at
   boundaries that keep calls and results together, carrying the instructions, bounded user
   excerpts and the active tail.

A compaction in the middle of a turn (after the turn has done something) appends a harness note
to continue the unfinished work; one between turns does not. The replacement is written to the
journal as a `step` record with `base: 0` and the compaction metadata, so a resume replays it
without another inference.

### What a summary costs

The summary is a normal request through the same client: the session's system prompt, its tools,
the part to summarise and the summary prompt as the last user message. It costs input and output
tokens like any request, and it is added to the session totals and to the running turn's budget
([`account`](../crates/sandcrab-agent/src/engine/turn.rs)). It is retried and clipped like any
request: if the prefix itself does not fit, the second attempt cuts tool results short and drops
images and thinking blocks. If the summary fails, the conversation is unchanged: when the
trigger came from prepare, the request is sent as it is with an error event; when it came from a
provider overflow, the turn ends with the provider's error instead. A cancel or a budget cap
ends the turn.

### Retries and failure behavior

- Each model request is retried up to five times by its client (6 attempts in all,
  `MAX_ATTEMPTS`), with backoff 1, 2, 4, 8, 16 s (plus up to 25% jitter), capped at 60 s, or the
  server's `Retry-After` (up to 300 s). A retry emits `Retry`; the failed attempt's output is
  void.
- One prompt may spend 20 retries in all by default (`Budget::max_retries`); past that the turn
  ends as `budget_exceeded` naming `retries`. Wall time, tokens and cost caps are off unless the
  operator sets them, and are checked before each request, never cutting a running request or
  tool short. A cost cap on a model with no known price cannot be enforced, and the session says
  so once.
- A context that does not fit ends the turn as `context_full` after one compaction attempt (no
  attempt when the host owns compaction); what the turn did is kept. An invalid request rolls
  the turn back. An image rejection is retried once without the images.
- A journal write that fails stops saving for good: the session goes on unsaved and says so
  once. A title write that fails is only the caller's error.

### Background flush (shipped) and background compaction (proposed)

These are different things:

- **Background journal flush is shipped.** A `step` record is written on the turn's path and its
  `fdatasync` runs off the task, at most every 250 ms. The turn loop never waits for the disk;
  the turn record is durable before `TurnFinished`.
- **Background compaction is a proposal.** [Background compaction and observational session
  memory](background-compaction.md) (implementation plan, proposed, 2026-12-18) would prepare a
  summary while a long tool call runs and publish it only at an inference boundary. It is not
  implemented. No savings are claimed for it here: the plan itself requires measuring
  foreground wait, extra calls and total spend against synchronous compaction before enabling
  it. It is session-local; it adds no cross-session recall, no vector database and no new
  service. Observational session memory (the observer and consolidator layers of the same
  proposal) is also a proposal, not shipped behaviour.

## External evidence

The agent context measurements live in the [agent baseline](bench/agent-baseline.md) (v0.3.0,
historical: it measured `crabagent`, the older binary name). Every number below names what it
measured, the workload and its limits. The token counts are local `o200k_base` counts; no model
provider was called for them.

| Number | Kind | Workload | Limits |
| --- | --- | --- | --- |
| Fixed prefix: 2,208 tok host sandbox, 2,321 tok sandboxed base template, at 0, 20 and 100 MCP tools; ceiling 2,500 | Measured in CI (`sandcrab-bench agent::budget`) | The prefix of a session, built by the agent's own code, with fake MCP tools of about 700 B each, in the same session directory | Local tokenizer over JSON parts; providers render schemas and framing differently. One template. Not a billing count |
| v0.3.0 fixed prefix: 2,983 tok at 0 MCP tools, 6,832 at 20, 21,904 at 100 | Measured, historical | `crabagent` 0.3.0 as `acp --host-sandbox`, fake model and fake MCP server on loopback, Linux x86_64 | v0.3.0 code and binary; Linux session path length differs from macOS by a few tokens; Claude's tokenizer differs by an unmeasured amount |
| v0.3.0 typical task: 30,087 tok sent, 6 requests, 23,910 cacheable (est.) | Measured, historical | 5 tool calls (`list_dir`, `grep`, `file_read`, `file_edit`, `bash` running tests) then an answer | Same as above; "cacheable" is an estimate of the identical leading part, not a real cache |
| v0.3.0 large output: 244,704 tok sent, 5 requests, peak request 92,079 | Measured, historical | A 1 MiB log: `bash cat`, `file_read`, `grep ERROR`, `bash seq 1 200000` | Same as above; the caps of that version differ from today's |
| v0.3.0 long session: 7,992,609 tok sent, 101 requests, 1 compaction, 7,720,056 cacheable | Measured, historical | 50 prompts, one tool call each: 30 reads of a 16 KiB file, 10 searches, 10 `wc` | Same as above; one fixed workload, not a general cost per prompt |
| Agent start to `session/new`: p50 6.2 ms (musl) and 5.6 ms (glibc); p95 14.8 ms and 6.7 ms | Measured, historical | 20 timed starts after a warm-up of `crabagent acp --host-sandbox`, no sandbox | Agent startup only, not sandbox startup; macOS not measured |
| Journal step write: 0.3 ms median and p95 | Measured on a build host | Debug build, 4 KiB tool result, spinning disks; budget 1 ms | One host and one record size; not a promise for every disk |

**When to prefer a smaller prompt.** The structure above means every request resends the fixed
prefix. In the v0.3.0 baseline that prefix was 59% of the typical task's tokens, and the long
session resent it 101 times (about 300k tokens). The current prefix is measured at 2,208–2,321
tokens (see the table), but it is still resent on every request. Prefer fewer direct tools and
skills, deferred discovery for large MCP catalogs, and a lower `--max-result-bytes` when the
window is small or the task is short; a lower `--compact-at` compacts earlier, which trades more
summary calls for smaller requests. `crab --context-report` prints the prefix part by part, with
bytes and the agent's own estimate.

**When to prefer a host-managed context.** If the host already stores the conversation, searches
it or decides retention, declare `sessions` (and `compaction`) host-owned: Sandcrab then writes no
journal and never compacts, and the host decides what is kept and what is sent. The cost is that
Sandcrab cannot resume the session for you (`--resume` / `--continue` are refused) and a
"context too long" answer ends the turn instead of being compacted. If the host only wants to
decide what is recalled, keep Sandcrab's session and compaction and supply a memory or
knowledge provider instead: those are scoped reads, not a second copy of the history.

**Sandbox startup stays separate.** Spawn and boot times measure a backend starting a sandbox,
not the agent's context. For example, Vercel Sandbox spawn takes 2.6–3.8 s in image mode and
5.8–8.2 s in upload mode through a relay with the `base` template (measured backend benchmark;
its workload and limits are in [cloud-vercel.md](cloud-vercel.md); see also
[benchmarks](bench/README.md)). The numbers above measure model context, agent startup or
journal cost. They are not comparable with backend startup, and this guide does not add them
together or use one to explain the other.
