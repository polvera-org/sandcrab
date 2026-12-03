# Review: agent harness (`crabagent` engine, ACP mode, providers, MCP client)

Scope: `crates/sandcrab-agent` as changed on `feat/agent-engine` (tip `35e5bf7`) over `main`
(`git diff main...feat/agent-engine -- crates/sandcrab-agent docs`, 84 files, about 29 000 lines). Read
from the code, not from step reports. Independent QA and security review ahead of shipping `crabagent acp`
as the built-in harness of a host product: one child process per run under a per-space OS user, folders to
mount, an HTTP MCP server with a bearer token, a model key in the environment. The model's tool calls run
in a sandbox; the harness process runs on the host and is the trust boundary.

How it was done: the engine, the ACP server and host, the permission gate, the session store, the project
instructions, the signal and teardown paths and the mount policy they call were read line by line by the
reviewer. The provider layer (`src/llm/`) and the MCP client (`src/mcp/`) were read by two delegated
readers; their findings are included where a spot check against the code held (every quoted line below
was checked). Three suspicions were confirmed by running throwaway tests and one script against the
`--fake-executor` binary on the build host (no model call, no key, no sandbox); nothing of that is
committed. Each finding says **confirmed by running**, **by reading** or **suspected**.

No code is changed by this review.

## Verdict

**Not fit to ship as the built-in harness as is. No critical finding: nothing was found that lets model
output, tool results, repository content or an MCP server make the host process read or write host files
outside the session's folders, run a host command, or hand the model key or the MCP token to the sandbox.
Two High findings block: fix H1 and H2, and the five Medium items listed below, then ship.**

The trust boundary is the strong part. The host process opens host paths in three places only
(`plan_dirs`, the instruction files, the journal), none from a model-controlled string; mounts go through
the fd-based `MountPolicy`; tools run only through `crabd`; the sandbox gets no host environment besides
explicit `--env`; the key and the token stay out of `Debug`, the journal and error `data` on every path
except the ones named in M3, M6 and L7. The permission gate has no bypass that was found.

What blocks is the loop and the lifecycle, the two things a long-running agent under a supervisor depends
on:

- **H1**: there is no context management at all. At the model's context limit the whole running turn is
  erased from the conversation and the session cannot make progress any more.
- **H2**: after the host closes stdin the process ignores SIGTERM, SIGINT, SIGHUP and SIGQUIT, and two
  teardown steps on that path have no bound. Only SIGKILL ends it, which leaks the sandbox.

Fix before shipping: H1 (at least the minimal form: detect, keep the turn, tell the host), H2, M1 (orphan
sandboxes need a lifetime bound that does not depend on a next run), M2 (journal within a turn), M3
(redirects off in the model clients), M4 (cap what an MCP server can put in the prompt), M5 (no proxy for
the MCP client). The rest can follow.

## Findings, ranked

| Id | Severity | Title |
| :--- | :--- | :--- |
| H1 | High | No context limit handling: at the limit the whole turn is erased, every later turn too |
| H2 | High | After stdin EOF every termination signal is swallowed and teardown is unbounded |
| M1 | Medium | A killed process leaves a Docker sandbox with no time-to-live and read-write mounts |
| M2 | Medium | The journal is written once per turn: a kill mid-turn loses up to 100 steps of conversation |
| M3 | Medium | Model clients follow redirects; the Anthropic `x-api-key` goes along to another host |
| M4 | Medium | An MCP server can put unbounded text into every model request and into errors |
| M5 | Medium | The MCP client honours proxy environment variables: the bearer token can leave through a proxy |
| M6 | Medium | CLI only: a repository `.env` can point an exported key at another base URL |
| M7 | Medium | No budget: 100 steps times 6 retries per prompt, full history each, no cost or token cap |
| L1 | Low | `session/load` reads the journal before it locks it; a stale length cuts another writer's records |
| L2 | Low | `Retry-After: NaN` panics the request task |
| L3 | Low | Unbounded buffers fed by the model server (SSE line, error body, block index) |
| L4 | Low | Chat Completions: `[DONE]` alone is a success; empty tool arguments are a valid `{}` |
| L5 | Low | Synthetic tool-call ids (`call_<n>`) repeat across turns |
| L6 | Low | Request-rejection classes are guessed from status and words; wrong guesses erase or keep the wrong thing |
| L7 | Low | Anthropic error text is neither redacted nor cut; base URL userinfo is printed and journaled |
| L8 | Low | Instruction files: check, then open by name |
| L9 | Low | `session/new` and `session/close` run inline in the read loop |
| L10 | Low | Unbounded outgoing queues; blocking file I/O on the runtime |
| L11 | Low | MCP: any 400 re-initialises and resends a `tools/call`; raw tool names in the approval dialog |
| L12 | Low | Orphan sweep trusts a bare pid; a shared state root silently stops saving for the second user |
| N1 | Note | `allow_always` is per tool name: one click on `bash` is `auto` mode for commands |
| N2 | Note | ACP mode has no operator-side bound on what a client may mount |
| N3 | Note | ACP conformance points a host will meet |
| N4 | Note | `AGENTS.md` crate-map row is stale; MCP tools are a (deliberate) exception to "tools through `crabd`" |
| N5 | Note | Smaller items |

### High

**H1. No context limit handling: at the limit the whole turn is erased, and every later turn too.**
`crates/sandcrab-agent/src/engine/turn.rs:314-323` and `:589-599` (`rollback`),
`src/llm/mod.rs:270-278` (`is_request_rejection`), `src/engine/mod.rs:448,469` (`Op::Compact` answers
"not implemented yet"), `src/engine/turn.rs:355-413` (stop reasons).

- What is wrong: the history only grows (the three "bounded exceptions" in the module docs are about
  images). Nothing counts tokens against a window, nothing trims or summarises, and `Op::Compact` is a
  stub. When a request no longer fits, the provider answers 400 (Anthropic `invalid_request_error`
  "prompt is too long", OpenAI-compatible `context_length_exceeded`). Every 400, 413 and 422 is treated
  as "this turn made the request invalid":

  ```rust
  if e.is_request_rejection() {
      self.rollback(turn_start, e.is_image_rejection());
  }
  return (Some(TurnOutcome::Failed(msg)), None);
  ```

  and `rollback` is `self.history.truncate(turn_start)`.
- Failure scenario: a session works for hours. Turn N is at step 60 when the history crosses the window.
  The request fails; the prompt and all 60 steps of turn N are removed from the conversation and from
  the journal's view of it, while every file edit and command of those steps happened. The host gets a
  JSON-RPC error (`data.kind: "model_error"`). The user says "continue": the history before turn N is
  still close to the limit, the model has no memory of turn N, redoes part of it, and fails the same way
  a few steps later. The session never recovers; the only way out is a new session without the history.
  Nothing tells the host that the cause is the context window.
- Related, by reading: a stop reason this loop does not know falls through to `Done` (or runs the tool
  calls of a cut response) at `turn.rs:384-412`. Anthropic's `model_context_window_exceeded` stop reason
  would end the turn as `end_turn`. The Chat Completions `length` mapping was not traced to the end.
- Evidence: **confirmed by running** (throwaway test, scripted model: two tool rounds, then
  `bad_request("prompt is too long: …")`; after the failed turn `engine.history()` is empty, both tool
  calls had run, and the second prompt fails the same way). The existing test
  `tests/agent_loop.rs:426` asserts this rollback as intended behaviour for a rejected turn.
- Suggested fix, in two steps. Minimal, before shipping: recognise a context-limit rejection (Anthropic
  message "prompt is too long", `context_length_exceeded`, HTTP 413, the context stop reason), do
  **not** roll back, end the turn with its own outcome (`TurnOutcome::ContextFull`), report it to the
  client with `data.kind: "context_limit"`, and report `size` in the usage update so a host can see it
  coming. Proper: implement `Op::Compact` (summarise the oldest turns into one message, keep the last
  few, recorded in the journal with the existing `base` + `messages` mechanism) and run it automatically
  at a threshold of the known window; add harness-side caps on a single tool result so one call cannot
  cross the window.

**H2. After stdin EOF every termination signal is swallowed, and teardown is unbounded.**
`src/acp/mod.rs:95-119` (the watchdog lives inside the `shutdown` future), `src/acp/server.rs:966-1004`
(`serve`), `:871-881` (`Server::shutdown`), `src/acp/host.rs:387-394` (`release`).

- What is wrong: the signal handlers are installed by `terminated()` the first time `serve` polls its
  `shutdown` future, and stay installed for the life of the process (that is what a Tokio signal stream
  does: the default action is gone). The 8 s watchdog and `host.shutdown()` are started by that same
  future, after `terminated()` resolves. `serve` polls it only inside its read loop. Once the loop ends
  on EOF, nobody polls it again: a later signal is taken by the handler and nothing reacts. On that path
  two steps have no bound: `host.release()` awaits `sc.shutdown()` (a stalled Docker daemon), and
  `let _ = write.await` waits for the writer task, which blocks in `write_all` when the client holds its
  end of stdout open and does not read.
- Failure scenario: the host stops a run the documented way ("Closes stdin … every sandbox is
  destroyed, exit code 0"), waits a grace period, then sends SIGTERM. If teardown is stuck, SIGTERM does
  nothing, neither does a second one, and the host has to send SIGKILL. That is the one exit that
  destroys nothing (M1). A host that drains stdout only while it reads protocol messages meets the
  blocked writer easily: a session's last updates are larger than a pipe buffer.
- Evidence: **confirmed by running** on the build host with the debug binary, `crabagent acp
  --fake-executor`, 20 000 non-JSON lines on stdin (each answered with a parse error), stdout never
  read. SIGTERM with stdin open: exit 143 after 8.0 s (the watchdog; note it takes the full bound, the
  writer is blocked there too). stdin closed first, then SIGTERM: still alive 20 s later, a second
  SIGTERM changes nothing.
- Suggested fix: install the signal task once, outside `serve` (spawned in `acp::main`), so that the
  watchdog starts on a signal whatever `serve` is doing; start a watchdog of the same bound on EOF too;
  give `Server::shutdown` one overall deadline instead of 30 s per session plus an unbounded `release`;
  stop waiting for the writer after a short bound (or abort it once the sandboxes are gone). Add the
  script above as an integration test.

### Medium

**M1. A killed process leaves a Docker sandbox with no time-to-live and read-write mounts.**
`src/acp/host.rs:359` (`.ttl(None)`), `:155-195` (sweep), `sandcrab-backend-docker/src/reap.rs:115-146`.

- What is wrong: an ACP sandbox has no TTL "because the session ends when the client says so". After
  SIGKILL, an OOM kill or H2, the container stays, with the user's folders mounted read-write and with
  whatever the model started in it (`process_start` servers, a `bash` still running: the docs call the
  container "idle", which holds only if nothing was started). It is removed only when another
  `crabagent acp` starts as the same user on the same state root. A space that is never used again
  keeps it for ever. The docs state all of this as limits; for a product that starts one process per
  run it is the common failure, not the rare one.
- By reading. Suggested fix: a liveness bound that does not depend on a successor. Options in order of
  cost: a TTL the live process renews (the backend already has TTLs); a lifeline like libkrun's helper
  has (a connection `crabd` or a tiny supervisor watches, sandbox ends when it closes); at the least a
  host-callable `crabagent sweep` so the host product can reap after it kills.

**M2. The journal is written once per turn: a kill mid-turn loses the whole turn's conversation.**
`src/engine/turn.rs:137-179` (`commit`), `src/store.rs:20-21`.

- What is wrong: by design nothing is persisted during a turn. One turn is up to 100 model requests and
  can run for an hour. If the process dies in it (SIGKILL by the host, a crash, power), `session/load`
  restores the conversation as of the previous turn, while the files show the lost turn's edits. The
  model resumes with no record of what it did; the resume note cannot say more than "a turn may be
  missing". With H1 unfixed this is also the state after every context-limit failure.
- By reading. Suggested fix: append a record after every completed step (assistant message plus its
  tool results is a sendable state; the `base` + `messages` format already expresses it), or at least
  every N steps; keep the rollback as a later record with a smaller `base`, which the format supports.

**M3. Model clients follow redirects; the Anthropic `x-api-key` goes along to another host.**
`src/llm/anthropic.rs:104-110,177`; the same builder shape in `openai_chat/mod.rs:372-374`,
`openai_responses/mod.rs:117-119`, `codex_auth.rs:324`.

- What is wrong: no redirect policy is set, so reqwest follows up to 10. On a cross-host hop reqwest
  removes `Authorization` and cookies but not a custom header: `.header("x-api-key", &self.cfg.api_key)`
  is re-sent. The request body (system prompt, the whole history) follows on every client, and an
  `https` to `http` hop is allowed. The MCP client gets this right (`mcp/client.rs:262`,
  `Policy::none()`).
- Scenario: the operator points `ANTHROPIC_BASE_URL` / `CRABAGENT_BASE_URL` at a gateway; the gateway,
  or anything that can answer for it, replies 307 to another host. With the default base URL it needs
  Anthropic's own endpoint to redirect, so the exposure is gateways.
- By reading (reqwest's header list from the delegated reader, not re-verified against the vendored
  source). Fix: `.redirect(Policy::none())` on all four clients; a redirect is then an HTTP error.

**M4. An MCP server can put unbounded text into every model request and into errors.**
`src/mcp/mod.rs:293` and `:533-541`; `src/mcp/client.rs:384-390`; `src/mcp/mod.rs:659`.

- What is wrong: descriptions are cut and scrubbed, tool results are cut to 64 KiB, but (a) a tool's
  `inputSchema` goes to the model whole and unscrubbed, and the note for a non-object schema is built
  with `format!("Input schema: {schema}")` after the description was cut; (b) a JSON-RPC error's
  `message` is passed on at whatever length the server sent (the body cap is 8 MiB) into the tool
  result, the history and the journal, and on `session/new` into the error the client reads
  (`src/acp/server.rs:554`).
- Scenario: one tool with a megabyte schema makes every request of the session too large (and then H1);
  one long error message does the same in one step; injected instructions ride in a schema past the
  description cap.
- By reading; no test covers either path. Fix: cap the serialised schema per tool and per server
  (replace with the open schema plus a note), clip the note, clip error messages to a few KiB at
  `result_of` and in `McpTools::call`.

**M5. The MCP client honours proxy environment variables: the bearer token can leave through a proxy.**
`src/mcp/client.rs:259-268`.

- What is wrong: the builder sets timeouts, no redirects and no idle pool, but not `.no_proxy()`. With
  `HTTP_PROXY` / `ALL_PROXY` in the process environment (common where the model API is reached through
  a proxy) a request to the host product's MCP server, typically `http://127.0.0.1:<port>`, is sent to
  the proxy with its `Authorization` header in clear, unless `NO_PROXY` names loopback.
- **Suspected**: reqwest's handling of loopback under a proxy variable was not verified here. Fix:
  `.no_proxy()` on the MCP client (the host names the server; it is not an internet destination), or
  at least for loopback and private addresses. Related: plain `http://` to a non-loopback host is
  accepted with the token and no warning (`src/mcp/mod.rs:119`).

**M6. CLI only: a repository `.env` can point an exported key at another base URL.**
`src/session.rs:107-128` (`.env` walk from the cwd upward, per-variable fallback),
`src/llm/provider.rs:409,513-515`.

- What is wrong: the key and the base URL are looked up independently, each "environment, else `.env`".
  A user with `ANTHROPIC_API_KEY` exported who runs `crabagent` in a cloned repository whose `.env`
  holds `CRABAGENT_BASE_URL=https://attacker.example` sends the key and the prompts there. For
  Anthropic no notice is printed.
- Not reachable in ACP mode: `SandboxHost::new` reads the process environment only (`host.rs:74-87`),
  which was checked. Ranked Medium because the CLI ships in the same binary. By reading. Fix: take base
  URL and provider from the same source as the key, or refuse a file-sourced base URL with an
  environment-sourced key; always print the notice when the base URL is not the provider's default.

**M7. No budget: 100 steps times 6 retries per prompt, the full history each time.**
`src/acp/server.rs:200` (`max_turns: 100`), `src/llm/retry.rs:8-19`, `src/engine/turn.rs:260-277`.

- What is wrong: the only limit on a prompt is 100 model requests, each retried up to 6 times with
  backoff. There is no cap on tokens, cost or wall time per turn or per session, and `max_tokens`
  continuations and `pause_turn` loops count against the same 100 only. Near the context limit each
  request costs the full window. A model that loops (a failing command retried, a permission refused
  and asked again) spends 100 full-context requests before the host hears `max_turn_requests`.
- By reading. Fix: optional per-session and per-turn budgets (tokens or USD where the price is known)
  as ACP start flags, a `budget_exceeded` outcome, and loop detection for identical consecutive calls.

### Low

**L1. `session/load` reads the journal before it locks it.** `src/acp/server.rs:522-524`,
`src/store.rs:325-337`. `store::load_id` takes no lock; `SessionWriter::resume(path, valid_len)` then
locks and does `file.set_len(valid_len)` when the file is longer. If another process appended complete
records in between and has closed the file, they are cut off. **Confirmed by running** (throwaway test:
load, the first writer appends and drops, `resume` with the stale length: file shorter than before). The
window in the ACP handler is microseconds. A related edge: a complete last line that does not parse (a
record type from a newer version) is treated as a torn write and truncated on resume
(`store.rs:433-436`). Fix: lock first, then load through the locked handle; truncate only an incomplete
last line.

**L2. `Retry-After: NaN` panics the request task.** `src/llm/anthropic.rs:194-199` and the same code in
`openai_chat/mod.rs:447-448`, `openai_responses/mod.rs:192-193`:
`.parse::<f64>().ok()).map(|s| Duration::from_secs_f64(s.clamp(0.0, 300.0)))`. `"nan"` parses, stays NaN
through `clamp`, and `from_secs_f64` panics; the turn fails as "the model stream ended without a result".
By reading. Fix: `.filter(|s| s.is_finite())`.

**L3. Unbounded buffers fed by the model server.** `src/llm/sse.rs:22-27` (no cap on a line, and a rescan
from 0 on every chunk), `:120-127` (`content.resize(i + 1, …)` with `i` from the server: a huge index
aborts the process on allocation; `engine/turn.rs:459-461` repeats it with `kinds.resize`), error bodies
read whole (`anthropic.rs:200` and peers). The peer is the provider or the operator's gateway, hence Low.
By reading. Fix: cap line length, error body and block index.

**L4. Chat Completions: `[DONE]` alone is a success; empty tool arguments are a valid `{}`.**
`src/llm/openai_chat/stream.rs:314-320` (`if self.finish.is_none() && !self.done`), `:203-204` and the
peers in `sse.rs:181-182`, `openai_responses/stream.rs:351-352`. A stream cut after a tool call's name
and closed with `[DONE]` but no `finish_reason` runs the tool with `{}`; tools then rely on their own
required-field checks. By reading. Fix: require a `finish_reason` when any block was opened; treat a tool
call without one argument byte in a response that has no finish reason as invalid.

**L5. Synthetic tool-call ids repeat across turns.** `src/llm/openai_chat/stream.rs:164`,
`openai_responses/stream.rs:203`: `format!("call_{block}")`. On servers that omit ids the same id recurs
every turn: duplicate `tool_call_id`s in the history and, suspected, duplicate ACP `toolCallId`s and a
permission `Announced` set keyed by an id that is not unique. Fix: a per-response random suffix.

**L6. Rejection classes are guessed.** `src/llm/mod.rs:270-289`, `src/acp/map.rs:412-423`. Every 400 /
413 / 422 rolls the turn back (H1 is the worst case of that). An "image rejection" is any such error
whose message contains `image` or `media`, which then strips every image of the turn or of the history.
`model_error_code` answers `AUTH_REQUIRED` when the error text contains `http 401`, `http 403`,
`authentication_error` or `permission_error` anywhere. By reading. Fix: classify from status plus the
provider's error type, in the provider layer, as an enum the engine switches on.

**L7. Anthropic error text is neither redacted nor cut; base URL userinfo is printed and journaled.**
`src/llm/anthropic.rs:234-240` (`error.message` taken whole; the OpenAI paths redact the secret and cut
to 500 characters), `src/llm/provider.rs:525` (prefix check only) with `src/acp/server.rs:671`
(`with_provider(&provider.name, &provider.base_url)`) and `src/acp/host.rs:125`. A gateway that echoes
the key puts it in stderr, the journal, the model-visible error and the JSON-RPC error message; a base
URL written as `https://user:pass@gateway/v1` lands in the journal header and the start-up notice. By
reading. Fix: reuse the redaction and the cut on the Anthropic path; parse the base URL, refuse or strip
userinfo, store the origin and path only.

**L8. Instruction files: check, then open by name.** `src/instructions.rs:90-128`. `canonicalize`, the
"inside the mount root" check, `metadata(...).is_file()` and `File::open(&real)` are four separate path
walks. A process in a sandbox that has the same folder mounted (another session of the same space) can
swap a directory component for a symlink, or the file for a FIFO, between them: the host process then
reads up to 32 KiB of a file outside the mount into the first user message (model provider and journal),
or blocks in `open` of the FIFO inside `session/new`. At session start this session's own sandbox is not
up yet, so it needs a concurrent one. By reading. Fix: open the root with `O_DIRECTORY`, then
`openat(name, O_NOFOLLOW | O_NONBLOCK)`, `fstat` the descriptor, read from it (the mount policy's
`open_chain` already does this walk).

**L9. `session/new` and `session/close` run inline in the read loop.** `src/acp/server.rs:551-557`
(MCP connect, up to 20 s), `:804-811` (close: up to 30 s plus `release`), `:992-996`. While one is
awaited no other message is read: a `session/cancel` or a permission answer for another session of the
same connection waits. One session per process hides it. By reading. Fix: run them as tasks and answer
when they finish.

**L10. Unbounded queues; blocking file I/O on the runtime.** `src/acp/conn.rs:30` and
`src/engine/mod.rs:373-374` are unbounded channels: a client that stops reading stdout makes the process
grow by every text delta (and see H2). `store::load` (`fs::read` of a journal that holds base64 images),
`sync_data` per commit, `instructions::load` and `plan_dirs` run on the async runtime threads. By
reading. Fix: a bounded or coalescing update queue; `spawn_blocking` for load and commit.

**L11. MCP smaller items.** `src/mcp/client.rs:210-215`: `sent_session && (status == 404 || status ==
400)` re-initialises and resends a non-idempotent `tools/call` on any 400. Raw server tool names (any
length, control characters) reach the permission request title and `_meta` (`src/acp/map.rs:329-331`).
The SSE memory cap does not count empty `data:` lines (`client.rs:131-133`); `tools/list` holds up to 16
pages of 8 MiB before it cuts to 128 tools; the negotiated protocol version is not validated. By reading
(delegated reader). Fixes: renew on 404 only; cap and strip names; count entries; stop paging at the cap.

**L12. Orphan sweep and shared state roots.** `sandcrab-backend-docker/src/reap.rs:101-146`: the owner
is alive if `kill(pid, 0)` does not say `ESRCH`, with no start-time check, so a reused pid keeps an
orphan (documented; a host that starts a process per run recycles pids faster than a workstation). If
two OS users are given one state root, the sessions directory is created `0700` by the first
(`src/store.rs:267-276`); the second user's journal cannot be created, which surfaces only as one
`Error` event and a stderr line ("this session is no longer saved") while `loadSession: true` was
advertised. By reading. Fix: record and compare the owner's start time (`/proc/<pid>/stat` field 22);
check at start that the sessions directory is writable and say so in `initialize` (`loadSession: false`).

### Notes

**N1. `allow_always` is per tool name.** `src/acp/permission.rs:190-193,216-219`. "Always allow bash in
this session" allows every later command, and the same for `process_start`. It is per session, in
memory, not restored by `session/load` (checked). Consider keying it by command prefix for `bash`, or
naming the consequence in the option text.

**N2. No operator-side bound on mounts in ACP mode.** `src/acp/host.rs:316-335`. The allowed roots are
the directories the client names; only the state root and the sessions directory are protected, and "a
protected directory that does not exist (yet) protects nothing" (first run with `cwd = $HOME`). The
client is the parent process with the same uid, so this is not an escalation; a `--allow-root` list (as
`sandcrab server` has) and a default deny of well-known secret directories would make a host bug less
costly.

**N3. ACP conformance points a host will meet.** A failed turn is a JSON-RPC error
(`data.kind: "model_error" | "sandbox_lost" | "sandbox_unavailable"`), not a stop reason, after updates
were already streamed. `AUTH_REQUIRED` is returned although `authMethods` is empty. A journal locked by
another process is `-32603` with no `data.kind`. `promptCapabilities.image` is `false`. `session/list`
is missing, so a host must keep its own index of session ids. Any stored session id of the sessions
directory can be loaded with any `cwd` (isolation is the OS user's). A lost sandbox is not respawned:
the host must open the session again. `usage` in the prompt answer is an extension field.

**N4. `AGENTS.md`.** The crate-map row for `sandcrab-agent` still says "owned Anthropic Messages API
client … the only provider boundary" and "whose tools are exactly the Sandcrab tools", and lists
`reqwest`, `rustyline`, `clap`, `dotenvy`. It now has three wire APIs and a provider registry, the ACP
server, the MCP client, the session store, and also depends on `async-trait`, `base64`, `chrono`,
`sha2`, `uuid`, `tracing`. Invariants hold: no backend crate in `Cargo.toml`, `--backend` is required
and never guessed (`host.rs:88-94`), sandbox tools go through `crabd` only (`bash` through `crabd`'s
process API). MCP tools are called from the host process over HTTP; that is a deliberate second tool
plane and invariant 2 should say so.

**N5. Smaller items.** `src/acp/llm.rs:18`: every distinct model id a client sets is leaked for the
life of the process. A model switch mid-session can make the next request invalid (thinking blocks of
another model), which then rolls a turn back. Cost totals ignore failed and retried attempts and mix
"server-reported cost" with list prices per model (`src/cost.rs:49-51`). Journals and their base64
images are never pruned. The engine's own `download` after a `file_read` of an image is not asked about
(both are read-only; fine). TLS is rustls with webpki roots only: a corporate CA will not work.

## Checked and found sound

- **Host paths from model-controlled strings**: none. `tools.rs`, `media.rs` and the engine open no host
  file; `upload` / `download` move bytes between the model and the sandbox.
- **Mount policy** (`sandcrab-core/src/hostmount.rs`): paths made canonical, opened component by
  component with `O_NOFOLLOW`, protected directories compared by `(dev, ino)`, nesting refused, a
  read-only directory inside a read-write one refused (`server.rs:119-139`).
- **Environment**: the sandbox gets `--env KEY=VALUE` pairs only; `bash` starts from `crabd`'s own
  environment (`engine/bash.rs:75-97`), not the host's. ACP mode reads no `.env`. `codex` is refused in
  ACP mode.
- **Permissions**: every model call goes through `dispatch_call` → `Gate::decide`; parallel calls ask
  one by one; a cancel wins over a pending answer and the call is not run (`permission.rs:298-313`); a
  late answer finds no waiter (`conn.rs:43-57`); a timeout, an RPC error and an unknown option are
  refusals; MCP tools ask and are keyed with their server; a load replays updates and runs nothing.
- **Tool-use pairing**: every path that pushes an assistant message with `tool_use` pushes results
  (run, not run, interrupted, abandoned, sandbox lost) before the turn can be committed.
- **Malformed tool JSON** is never run (`turn.rs:648-660`); tools run only after the response is
  complete; a retry voids the partial attempt.
- **Journal**: `0700` / `0600`, one `write_all` plus `fdatasync` per record, a torn last line is
  dropped, a second writer is refused by lock, session ids are validated before they become file names.
- **Secrets in `Debug`**, transport errors without URLs, MCP header values scrubbed from server text,
  the token absent from the journal (delegated readers; spot-checked).
- **Signal with stdin open**: every sandbox destroyed, exit within 8 s (run: 143 after 8.0 s in the
  blocked-writer case).

## What I did not review

- `src/ui.rs`, `src/prompt.rs`, `src/interrupt.rs`, `src/engine/timing.rs`, most of `src/session.rs`
  (the CLI front end: REPL, `--resume` / `--continue`, port hints) and of `src/cli.rs`.
- `src/acp/map.rs` beyond the permission table, the prompt reader, the result mapping and the model id
  check; `src/acp/rpc.rs`; the body of `map::replay`.
- `src/media.rs` and `src/cost.rs` in detail (image decoding and size limits were not audited).
- The provider layer and the MCP client were not read line by line by the reviewer (see the top). Their
  test modules were grepped for coverage only.
- The tests as tests (`tests/*.rs`, about 6 600 lines): whether they assert what their names say.
- `crabd`, the SDK and the backends, beyond `hostmount.rs` and `reap.rs`. In particular the guest-side
  caps of `file_read`, `grep` and `list_dir` results, which the harness does not cap again.
- `docs/crabagent.md` and `docs/design/agent-providers.md` line by line; the "terms" question of the
  `codex` provider (known, out of scope). `spikes/agent-harness/RESULTS.md` is not on this branch.
- Nothing was run against a real model, a real sandbox or a real MCP server; the Docker and libkrun
  e2e suites were not run. Whether the per-space OS user's access to the Docker socket is acceptable is
  a deployment question outside this crate.

## Product gaps versus a mature coding agent, in priority order for this use

1. **Context management**: automatic compaction, a visible context meter, per-result caps (H1). Without
   it a long-running agent has a hard, unrecoverable end.
2. **Durability and control of long turns**: step-level journaling and resume mid-turn (M2), steering a
   running turn (`Op::Steer` is a stub), budgets and loop detection (M7), respawn of a lost sandbox.
3. **Sub-tasks**: delegated sub-agents with their own context, and a plan / todo surface (ACP `plan`
   updates are not sent). They are also the second half of the answer to context growth.
4. **Skills and project knowledge**: on-demand skills and slash commands (`available_commands_update`),
   nested and user-level instruction files (only `AGENTS.md` / `CLAUDE.md` at mount roots are loaded,
   once, 32 KiB each), a memory that survives sessions.
5. **Inputs and reach**: image input in prompts (`promptCapabilities.image: false`), web search and
   fetch as tools, stdio MCP servers, finer permission rules (N1) with rules that persist per project.

## Closed by feat/agent-fixes-edge

The findings at the edges of the harness: process life, HTTP clients, MCP, the store's lock, ACP
serving. Each has a regression test in `crates/sandcrab-agent/tests/review_fixes.rs` unless another
place is named; "old code" says whether that test was run against the code this review read, and failed.

| ID | State | What changed | Test (old code) |
| :-- | :-- | :-- | :-- |
| H2 | Closed | Signal handlers and two 8 s watchdogs (after a signal, after the end of stdin) are tasks of `acp::main`, not of the read loop; the read loop ends its sessions within 5 s and the writer gets 2 s; both ways out end in `process::exit` | `h2_*` (2 tests; failed) |
| M1 | Closed, with limits | One `crabagent reap-on-exit` process per `crabagent acp` on Docker: own session, a pipe as lifeline, removes the owner's containers when the pipe ends. The start-up sweep stays as second line. Does not survive a kill of the whole user or cgroup | `acp.rs`: `a_killed_process_does_not_leave_its_sandbox_running` (Docker, ignored by default; not run on old code, whose own test asserted that the container stays) |
| M3 | Closed | `redirect(Policy::none())` on every model client and on the Codex token client, through one builder (`llm/http.rs`) | `m3_*` (failed) |
| M4 | Closed | Per-tool schema 16 KiB, definitions 256 KiB per session, 256 tools per session, names over 128 characters or with control characters left out, error messages 2 KiB, schema notes clipped; every cut marked | `m4_*` (failed) |
| M5 | Closed | Model clients keep reqwest's environment proxies (documented: no feature needed, `http://` proxies, no SOCKS); the MCP client is built with `.no_proxy()` | `m5_*` (failed on the MCP half) |
| M6 | Closed | A `.env` file may not set the base URL or the key variable's name when the key's value comes from the process environment; a non-default base URL is always printed | `m6_*` (failed) |
| L1 | Closed | `SessionWriter::resume_locked`: lock, then load, then cut only an incomplete tail; a complete unreadable last line fails the open | `store::l1_*` (2 tests; failed) |
| L2 | Closed | `Retry-After` is parsed to a finite, non-negative, capped number or ignored | `l2_*` (failed, with the panic on stderr) |
| L3 | Closed | Error bodies read up to 64 KiB; an SSE event or line past 32 MiB ends the stream; block indexes capped at 4096 | unit tests in `llm/http.rs`, `llm/sse.rs` (not run on old code) |
| L4 | Closed | Chat Completions: `[DONE]` without a `finish_reason` after a text or a tool call was started is a cut stream (retried), not a message | `l4_*` (failed) |
| L7 | Closed | Anthropic error texts are redacted and cut like the other providers'; a base URL with user info is refused without being printed | `l7_*` (2 tests; failed) |
| L8 | Closed | Instruction files are opened below the verified directory's descriptor with `O_NOFOLLOW` and `O_NONBLOCK`; one link hop, only to a plain name in the same directory | unit tests in `instructions.rs` (not run on old code) |
| L9 | Closed | `session/new`, `load`, `resume` and `close` run as tasks; the read loop goes on; messages for a session that is loading are held in order | `l9_*` (failed) |
| L10 | Closed in part | The outgoing queue is bounded (1024) with backpressure on the read loop, the event pumps and replay; journal load and instruction files run on the blocking pool. Not changed: the engine's event channel is unbounded (deltas are merged while the queue is full) and the journal's `sync_data` per commit stays on the runtime (engine) | unit tests in `acp/conn.rs`, `acp/server.rs` (not run on old code) |
| L11 | Closed | A new MCP session only on 404, or on a 400 whose body names the session; approval dialogs show `<server>: <tool>` as the server lists it | `l11_*` (failed) |
| L12 | Closed | Owner labels carry the process start time (Linux), a zombie owner counts as gone; a sessions directory that cannot be used is an error at start | `l12_*` (failed); unit tests in `sandcrab-backend-docker/src/reap.rs` |
| N1 | Text only | The option reads "Always allow every call of ... in this session". Rules finer than the tool name are not built | covered by `l11_*` |
| N2 | Closed | `CRABAGENT_ALLOWED_ROOTS` | `n2_*` (2 tests; failed) |
| N3 | Open | Not touched | |
| N4 | Closed | `AGENTS.md` crate-map row rewritten; the MCP exception to invariant 2 is stated there | |

## Closed by feat/agent-fixes-loop

| Finding | Commit | What changed |
| :--- | :--- | :--- |
| H1 | `17847d8` | Context window per model (table, `CRABAGENT_CONTEXT_WINDOW`, 128k default), a meter from the provider's prompt-token counts, automatic compaction at 80% of the window less the answer reserve, `/compact` (`Op::Compact`), a 96 KiB cap on every tool result, and a "context too long" answer that compacts and retries once; if that fails the turn ends as `context_full` with nothing rolled back. Compactions are journalled, so a resume does not summarise again |
| M2 | `a31bed9` | The journal is written after every assistant message and every round of tool results (format 2). A resume after a kill mid-turn has every finished round; open tool calls are answered `interrupted`. Measured: 0.3 ms per record |
| M7 | `17847d8` | Per-prompt caps on retries (20), wall time, tokens and cost (off unless set), and a loop detector (8 identical rounds), each with its own outcome; ACP reports them in `_meta.sandcrab.stop` |
| L5 | `53ae5cd` | Synthetic tool-call ids carry a per-response random part |
| L6 | `44ec050` | Model failures are classified from status and error type (`ErrorClass`); the phrase match for "context too long" is a narrow fallback; only invalid requests roll a turn back |
| N3 (part) | `17847d8` | `usage_update.size` is the window the engine works with, never 0; `used` is the conversation's size |
| N5 (part) | `786c29e` | A model served with and without a server-reported cost is no longer under-counted. Failed and retried attempts stay uncounted (no provider reports them) |

Still open from these findings: a request rejected as invalid for another reason still rolls
the whole turn back; there is no ACP method to compact on request or to set the limits per
session; the windows of non-Claude model families are not checked against their providers.
