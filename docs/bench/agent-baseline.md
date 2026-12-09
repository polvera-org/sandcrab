# crabagent context and resource baseline (v0.3.0)

Issue #21, for the v0.4.0 context-economy work (#25 to #28): what `crabagent` sends to the
model and what it costs the machine, measured before anything is changed, with one proposed
target per metric. The maintainers accepted the proposed targets on #21 (2026-12-08); they are in
the last column. The fixed-prefix target is checked by a `cargo test` on every CI run (#25, see
[Enforced in CI](#enforced-in-ci)).

## How it is measured

`sandcrab-bench agent` (`crates/sandcrab-bench/src/agent/`) runs the real `crabagent` binary as
`crabagent acp --host-sandbox`, the way a host program drives it. The tools run in the agent's own
process, so no Docker, VM or `crabd` is needed, and the same run works on Linux and on macOS. The
agent talks to two fakes on loopback:

- **A fake model**: an Anthropic Messages endpoint that plays a script. It picks its answer from
  markers in the request (`[task N]`, tool use ids `toolu_bench_N_K`), so it stays on script
  across compactions. It reports each request's own token count as `input_tokens`, so the agent's
  context accounting and compaction run on the numbers this report shows.
- **A fake MCP server** (streamable HTTP) with 20 or 100 generated tools. Each is shaped like a
  project-tracker tool: a two-sentence description and five described parameters, about 700 bytes
  of JSON.

**Tokens** are counted locally with OpenAI's **`o200k_base`** (the encoding of GPT-4o, GPT-4.1,
the o-series and GPT-5), through `tiktoken-rs` 0.12. No provider is called and nothing is spent.
A request is counted in parts: the system text, the tool definitions as compact JSON, and each
message as compact JSON. Limits of the method:

- Providers render tool schemas and message framing in their own formats, so the JSON parts are
  close to what a provider bills, not equal to it. The gap was not measured.
- Claude uses its own tokenizer, which is not public. Anthropic's `count_tokens` endpoint is free
  but needs a key, so it was not used. Claude counts will differ from these; by how much was
  not measured.
- The session directory's path appears in the system prompt and in tool output. The bench uses
  `<temp dir>/sandcrab-agent-bench/<scenario>/work`. On Linux that is under `/tmp`. On macOS the
  temp dir is longer, which adds a few tokens per request (see the Mac command below).

The fixture project and the scripts are deterministic. Token counts were identical across
repeated runs and across the musl and glibc builds, which carry the same agent code.

### Scenarios

| Scenario | What the model does |
|---|---|
| **prefix** | One session with 0, 20 or 100 MCP tools; one prompt, "say hello". The first request's system prompt and tool definitions are the fixed prefix. |
| **typical** | One prompt: fix a small bug. 5 tool calls (`list_dir`, `grep`, `file_read`, `file_edit`, `bash` running the tests), then a short answer. The edit is checked on disk, so the tools really ran. |
| **large-output** | One prompt about a 1 MiB service log: `bash cat` of it, `file_read` of it, `grep ERROR` (about 440 matching lines), `bash seq 1 200000` (1.3 MB). Each raw output is far larger than a tool result may be. |
| **long-session** | 50 prompts, one tool call each: 30 reads of a 16 KiB source file, 10 searches, 10 `wc` commands. Resident memory is read before the first prompt and after the last. |
| **start** | 20 timed starts (after one warm-up): `crabagent --version` to exit, and `crabagent acp --host-sandbox` to the `initialize` answer and to the `session/new` answer. |

"Tokens sent" is the sum of every request's input tokens: what a provider would bill with no
prompt cache. "Cacheable (est.)" is the part identical to the start of the previous request
(system, tools and the same leading messages), which a prompt cache could serve. It is an
estimate: real caches work on breakpoints and minimum lengths.

## Results

Binaries: the v0.3.0 release archives, checked against the release's `SHA256SUMS`. The agent
code on `main` is unchanged since v0.3.0.

- `crabagent-0.3.0-x86_64-unknown-linux-musl`: static, `host-sandbox` only, sha256 `7dbb10b3d763…`.
- `sandcrab-0.3.0-x86_64-unknown-linux-gnu` / `crabagent`: glibc, every backend.

Linux host: x86_64, 2 CPUs (cgroup quota) of 4, 4 GiB memory limit, a shared agent machine, load
average about 2 during the runs. Results:
[`agent/20261208T204722Z-linux-x86_64-musl.json`](agent/20261208T204722Z-linux-x86_64-musl.json),
[`agent/20261208T204800Z-linux-x86_64-gnu.json`](agent/20261208T204800Z-linux-x86_64-gnu.json).
The bench itself was a debug build; that does not change what it measures.

### Baselines and proposed targets

Token rows are the same on every build and platform, except for the few tokens of the session
directory's path noted above. The Mac column is for the maintainers to fill in. The command is
below.

| Metric | Linux x86_64 (v0.3.0) | Apple Silicon (v0.3.0) | Proposed target | Accepted |
|---|---|---|---|---|
| Fixed prefix, 0 MCP tools | **2,983 tok** / 12.9 KiB (system 643, tools 2,340) | _same, ± path_ | **≤ 2,500 tok** | **≤ 2,500 tok**, enforced in CI (#25) |
| Fixed prefix, 20 MCP tools | **6,832 tok** / 29.2 KiB | _same, ± path_ | **≤ 2,500 tok** (no growth per MCP tool) | **≤ 2,500 tok**, enforced in CI (#25) |
| Fixed prefix, 100 MCP tools | **21,904 tok** / 93.3 KiB | _same, ± path_ | **≤ 2,500 tok** (no growth per MCP tool) | **≤ 2,500 tok**, enforced in CI (#25) |
| Typical task, tokens sent | **30,087 tok** (6 requests; 23,910 cacheable) | _same, ± path_ | **≤ 27,000 tok** | **≤ 27,000 tok** |
| Large-output task, tokens sent | **244,704 tok** (5 requests; peak request 92,079) | _same, ± path_ | **≤ 150,000 tok** | **≤ 150,000 tok** |
| Long session (50 prompts), tokens sent | **7,992,609 tok** (101 requests, 1 compaction; 7,720,056 cacheable) | _same, ± path_ | **≤ 5,000,000 tok** | **≤ 5,000,000 tok** |
| Resident memory, idle | musl **6.9 MiB**, glibc **10.7 MiB** | _fill in_ | **≤ 16 MiB** | **≤ 16 MiB** |
| Resident memory, after 50 turns | musl **9.9 MiB** (peak 10.8), glibc **17.2 MiB** (peak 17.4) | _fill in_ | **≤ 32 MiB** | **≤ 32 MiB** |
| Start to `session/new`, p50 | musl **6.2 ms** (p95 14.8), glibc **5.6 ms** (p95 6.7) | _fill in_ | **≤ 25 ms** | **≤ 25 ms** |
| Start, `--version` p50 | musl 2.1 ms, glibc 3.0 ms | _fill in_ | (reported, no target) | (no target) |
| Binary size | musl **11.5 MiB** (12,017,680 B), glibc **17.4 MiB** (18,234,472 B) | **14.2 MiB** (14,842,944 B, from the release archive) | **≤ 20 MiB** for every release build | **≤ 20 MiB** for every release build |

### Enforced in CI

`cargo test -p sandcrab-bench` (part of CI's `cargo test --workspace`) runs
`agent::budget::tests::the_fixed_prefix_keeps_its_budget`
([`crates/sandcrab-bench/src/agent/budget.rs`](../../crates/sandcrab-bench/src/agent/budget.rs)).
It builds the fixed prefix of an `acp --host-sandbox` session with the agent's own code (the
function `session/new` uses), with 0, 20 and 100 of this bench's MCP tools read through the
agent's own MCP client, in the same session directory as above, and counts it with the same
`o200k_base` tokenizer. No binary, provider or network outside loopback is needed.

The prefix is above the 2,500-token target today, so each count has a **ceiling**: the count
measured on `main` when the test was added (after the rename to `sandcrab-agent`, #23):

| MCP tools | Measured on `main`, 2026-12-09 | Ceiling | Target | Gap to target |
|---:|---:|---:|---:|---:|
| 0 | 2,925 tok (system 585, tools 2,340) | 2,925 | 2,500 | 425 |
| 20 | 6,774 tok (system 1,020, tools 5,754) | 6,774 | 2,500 | 4,274 |
| 100 | 21,846 tok (system 2,556, tools 19,290) | 21,846 | 2,500 | 19,346 |

A **sandboxed** session's prefix is measured too (`sandbox_prefix`: an `acp` session on a
Sandcrab sandbox, template `base`, network `disabled`, no MCP tools). Its system prompt carries
the text a host-sandbox prefix leaves out: the sandbox's opening line, the `/tmp` and `$HOME`
notes and the template's browser. The tools are the same. Lines only a command-line session
writes (published ports, one-shot, cache directory) are not in it.

| Session | Measured, 2026-12-09 | Ceiling (`SANDBOX_CEILINGS`) | Target | Gap to target |
|---|---:|---:|---:|---:|
| sandboxed, `base`, 0 MCP tools | 3,038 tok (system 698, tools 2,340) | 3,038 | 2,500 | 538 |

The test fails when a count goes over its ceiling, and names the parts of the prefix with their
token counts. It also fails when a count falls more than 50 tokens under its ceiling, and says
what to lower the ceiling to: the ceiling only moves down. Once a count is at or under 2,500, the
target is its ceiling. Cutting the prefix is the work of #26 (`tool_search` / `tool_call`) and #27.
The tool definitions are unchanged since v0.3.0; the 58 tokens of difference with the table above
are all in the system prompt.

`sandcrab-agent --context-report` prints the same prefix for a session in the current
directory, part by part, with bytes and the agent's own token estimate (about 3 bytes per token,
what its context accounting uses before a provider reports usage). It cannot print `o200k_base`
counts: the tokenizer's 3.6 MB vocabulary would push the release binaries toward the 20 MiB
size target, so it stays in the test.

### Why these targets

- **Fixed prefix ≤ 2,500 tokens, the same with 0, 20 and 100 MCP tools (#25, #26).** #26 moves
  the process tools, `upload`, `download` and every MCP tool behind a fixed `tool_search` /
  `tool_call` pair. Those seven built-in tools cost 846 tokens today. If the two new tools take
  about 125 tokens each, the net saving is about 600 tokens, from 2,983 to about 2,400. MCP tools then add
  nothing to the prefix, which is #26's own done-when.
- **Typical task ≤ 27,000 tokens sent.** The prefix is resent with each of the 6 requests, so it
  is 59 % of the task (6 × 2,983 = 17,898 tokens). A 2,500-token prefix saves about 2,900 tokens
  on its own. The rest of the task (tool results of 144 to 1,167 tokens) has little left to cut.
- **Large output ≤ 150,000 tokens sent (#27).** Today the four results take 14,257, 42,980, 6,736
  and 16,561 tokens, and the last request is at 46 % of a 200k window after one prompt. If each
  result's cap is a share of the room left before compaction (for example an eighth), the same
  four calls sum to about 150k, and every later turn of the session gets cheaper too. A tighter
  target (for example 100k) would need a cap of about a sixteenth of the room, which may cut
  output the model needs. The maintainers should choose between the two.
- **Long session ≤ 5,000,000 tokens sent (#28).** Requests average 79k tokens, because 30 file
  reads of 5 to 6.7k tokens stay in the history until the single compaction at about 140k.
  Turning tool results older than about ten turns into stubs keeps the average near 50k:
  101 × 50k ≈ 5M. Two guards go with this target. The session still has to finish when every
  summary request fails (#28's done-when). And every stub rewrite moves the cacheable prefix, so
  uncached tokens, 272,553 today, should not more than double.
- **Memory, start time, binary size: keep them where they are.** They are already small. The
  targets leave room for v0.4.0 (`sandcrab-agent serve` brings an HTTP server) without letting
  them grow unnoticed: idle about 1.5 × the glibc figure, after-50-turns about 2 ×, start about
  4 × p50 (macOS code-signing checks are unmeasured), size about the largest build plus 15 %.

### The biggest context costs

1. **Every request resends the prefix.** The 2,983-token prefix is 59 % of the typical task's
   tokens. In the long session it is resent 101 times, about 300k tokens.
2. **MCP tools cost about 190 tokens each, twice over.** A tool definition takes about 170 tokens.
   The system prompt also lists every tool by name (`# Tools` in `prompt.rs`), about 20 more
   tokens per tool. The system prompt grows from 643 to 2,614 tokens with 100 MCP tools, and the
   prefix grows 7×, to 21,904.
3. **The tool-result cap counts bytes, at 3 bytes per token, but log-like output is denser.**
   That output tokenizes at 2.3 bytes per token, so one capped `file_read` of the log (95.9 KiB)
   is **42,980 tokens**: 21 % of a 200k window from a single call. #27 should cap in tokens, or
   assume about 2 bytes per token.
4. **Caps differ by tool.** The same log is 33 KB (14,257 tokens) through `bash cat` and 96 KiB
   (42,980 tokens) through `file_read`. `seq` gives 38.7 KB, and `grep` 19.6 KB (6,736 tokens).
5. **Long sessions pay mostly for history.** 50 short prompts send 8.0M tokens. 96.6 % of them
   are cacheable, so the prompt cache, not the prefix, decides the bill. With perfect caching,
   uncached input is 272,553 tokens. The largest built-in tool definitions are `grep` (255) and
   `bash` (243).

## Running it

```bash
# Build the bench and the agent (one target; add -j 2 on a small machine)
cargo build --release -p sandcrab-bench -p sandcrab-agent

# Measure (about 40 s). Prints the tables; writes docs/bench/agent/<UTC>-<label>.json
target/release/sandcrab-bench agent --agent target/release/sandcrab-agent --host-label <label>
```

Options: `--mcp-tools 0,20,100`, `--long-turns 50`, `--start-runs 20`, `--settle-ms 2000`
(wait before each memory sample), `--work-dir <dir>` (where the scratch directory
`sandcrab-agent-bench` is made, removed before and after the run), `--no-write`. Any agent
binary works with `--agent` (`--crabagent` still works), for example a release archive's, a 0.3.x
`crabagent` too.

**For the Mac column** (Apple Silicon, from the repository root, Docker not needed):

```bash
cargo build --release -p sandcrab-bench -p sandcrab-agent
target/release/sandcrab-bench agent --agent target/release/sandcrab-agent \
  --host-label mac-m2 --work-dir /tmp
```

`--work-dir /tmp` keeps the session path short. It resolves to `/private/tmp`, 8 bytes longer
than on Linux, so the token rows can come out a few tokens higher. To measure the shipped build
instead of a local one, pass the `crabagent` from `sandcrab-0.3.0-aarch64-apple-darwin.tar.gz`.
On macOS, memory is read with `ps -o rss=`, which gives no peak.

A test runs the whole bench against a binary and checks what it reports:
`SANDCRAB_BENCH_AGENT=<binary> cargo test -p sandcrab-bench -- --ignored measures_a_real_agent`.
