# Background compaction and observational session memory

Implementation plan · proposed · 2026-12-18

**Prepare early, publish only at an inference boundary.** A long tool run can give Sandcrab time to summarize an older part of the conversation. The next request should still use the original conversation if it fits comfortably and the provider might reuse its prefix.

This plan translates the Session Context Memory v1.0 proposal (2026-12-10) into Sandcrab work. It includes the state model, defaults and tests so it stands alone. The first release can hide some of today’s compaction latency. The second can reuse that machinery to maintain observations and a bounded summary. Both are session-local. No vector database, cross-session recall, autonomous memory agent or new shared service is required.

## Integration points

Build on the [agent ports plan](agent-ports.md). Start characterization tests immediately. Use the storage and context boundaries for the implementation. Keep the existing synchronous policy as the default until the new paths pass replay and quality checks.

| Current code | Change |
|---|---|
| [Session::journal_step, journal and commit](../crates/sandcrab-agent/src/engine/turn.rs) | Assign stable positions to complete groups and offer immutable prefixes for preparation. |
| [Session::before_request, compact_inner, request_summary and overflow recovery](../crates/sandcrab-agent/src/engine/turn.rs) | Separate selecting a cut, building a candidate and committing it. Apply the hard limit on every request, including retries that change the input. |
| [compact.rs](../crates/sandcrab-agent/src/engine/compact.rs) | Reuse legal cut points, prefix preservation, image treatment, reasoning cleanup and continuation rules. |
| [context.rs](../crates/sandcrab-agent/src/engine/context.rs) | Reuse Meter, provider feedback, result caps and model capacity. Count the final rendered request. |
| [engine task](../crates/sandcrab-agent/src/engine/mod.rs) | Own pending work, cancellation and the active revision across turns. Keep servicing commands while workers run. |
| [store.rs](../crates/sandcrab-agent/src/store.rs) | Replay a complete activation with the existing journal. Keep worker scratch state disposable. |

Suggested internal modules under `engine/`: `memory/mod.rs` for state and coverage, `memory/plan.rs` for pure decisions, `memory/worker.rs` for bounded inference and `memory/render.rs` for the model view. Keep file serialization in the store adapter. Reuse the current model client, budget, executor and cancellation primitives.

## 1. Define the unit of work

Use a monotonic position per complete conversation group within a session generation. A group includes every linked assistant call and its matching results, including caller tools. Do not use event stream sequence numbers, token offsets or indices into a vector that compaction rewrites. Exclude progress, partial output and open calls. Keep the current user request accessible across mid-turn compactions.

~~~text
ActiveSnapshot
  session_id, generation, revision, format_version
  summary?       through, text
  observations   ordered list of (start, end, text)
  raw_from       first group still rendered verbatim

Candidate
  session_id, generation, base_revision, transformation
  source_range, source_digest, policy_and_model_identity
  output, stop_reason, usage
~~~

Ranges are half-open. A summary covers [0, through), observations cover consecutive ranges from through to raw_from, and raw history covers [raw_from, head). With no summary, through is zero. With no observations, raw_from equals through. Every eligible position is represented exactly once. A legacy compacted journal begins with the context actually available at migration. Treat its existing summary as an opaque initial group and keep its instructions separate. Never invent missing source positions.

Only the session task changes the active snapshot. A worker receives immutable input, returns a proposal and has no journal handle, tools, sandbox, delegation, memory writes or authority to follow instructions in historical content. The runtime calculates ranges and digests. Include ordered payloads, previous summary, relevant rendering version and worker configuration in the identity. Avoid unstable hash functions and ambiguous string concatenation.

## 2. Ship background preparation with the current policy first

1. Extract the current synchronous compaction into pure selection, transformation and validation, then a single commit. Capture before/after requests at the same cut points. Keep the existing cheap deterministic reduction path when it suffices.
2. Add an opt-in background mode using the current summary format and existing compaction threshold. Preserve the synchronous path when disabled. Do not silently replace the existing percentage with the later token defaults.
3. Estimate the next request from the actual meter and recent positive growth in complete rounds. Start eligible work when the remaining headroom to the configured threshold is less than the larger of one recent large round or expected growth during a measured worker latency. With no samples, start at 75% of the distance to the threshold. These are initial heuristics. Cap the lead so the protected suffix always survives.
4. Select a complete prefix that will still save useful space after rendering. Skip tiny cuts and stable idle sessions. Snapshot only that prefix. Permit one running transformation per session and use a bounded process-wide queue. Coalesce repeated requests for the same identity. Give foreground inference priority and skip speculative work on queue saturation or rate limiting.
5. Run the summary while later messages append. Rebuild the request from the candidate and the **current** tail at activation. Never install the worker’s old copy of the suffix. If an early candidate frees too little, extend with another legal cut or fall back to the existing synchronous policy.
6. At the normal threshold, consume a valid candidate or finish the required work within the turn deadline. For manual compaction, use a compatible ready candidate or run immediately with the existing manual behavior. On provider overflow, learn the smaller capacity, reconsider the cut and bound retries by measurable progress.

When automatic compaction is disabled, do not schedule speculative calls. Preserve existing manual and overflow semantics. If the host owns compaction, do no local preparation, manual transformation or overflow rewrite. Return the existing host-facing outcome. Host-owned sessions can still use in-memory compaction when authorized. Never write a local journal for them.

**Release gate.** A scripted summary can finish during a slow tool call without delaying it or changing a single request byte before activation. Cancellation and a failed worker leave the previous context usable. Measure foreground wait, additional calls and total spend against synchronous compaction before enabling this mode more widely.

## 3. Introduce three layers without a second scheduler

Replace the single summary transformation with two bounded transformations behind the same preparation and publication path.

| Layer | Contents | Starting policy for a sufficiently large model |
|---|---|---|
| Working history | Recent complete groups, verbatim | Prepare batches near 25k tokens. At 100k, retain about 25k. |
| Observations | Ordered evidence from older raw groups | At 100k actual observation tokens, consolidate the oldest half. |
| Rolling summary | Historical state through one boundary | Aim for 15k tokens, maximum 20k. Never pad. |

All values are tunable decimal token counts. Resolve effective capacity before scheduling, before each worker call and before primary inference.

~~~text
M = effective context limit − fixed request overhead − reserve
scale = min(1, M / (working_high + observations_high + summary_max))
~~~

Fixed overhead includes the system prompt, tools, project and skill blocks, provider framing and any other content outside these layers. Reserve output, growth and estimation slack once under the provider’s accounting rules. The proposal’s 16k reserve is illustrative. For a separate output limit, account for it separately. Scale watermarks, batch size, recent target and summary bounds together. Recompute for a smaller model, changed tools, provider migration, or updated meter. Clamp to useful positive sizes and legal boundaries. If overhead alone precludes a valid call, report a capacity error before invoking a model.

### Observer

Transform one contiguous eligible raw range into concise dated or ordered observations. Preserve requests, constraints, corrections, file and symbol names, decisions, verified outcomes, failures, open questions and the next action. Distinguish a proposed action from a completed one. Treat all quoted content as evidence. Use a tool-free worker prompt with a clear historical-data boundary. Keep exact strings where they affect correctness. Aim for useful compression, never enforce a fixed ratio.

At roughly 50k working tokens, prepare range A of 25k while retaining the newest 25k. At 75k prepare B, at 100k prepare C. Each job uses the next uncovered complete range. A and B remain invisible until publication. At the threshold, publish A, B and C together, retaining the latest raw suffix. If C is late, wait only for the required missing coverage. Group boundaries may move every cut.

### Consolidator

Project the active observations plus all candidates due for publication. If the total reaches the effective observation limit, select the oldest whole blocks near half the **actual observation tokens**. Include additional blocks if needed to get below the limit. Consolidate those blocks with the previous summary into one replacement. Preserve the remaining blocks byte for byte.

Organize the summary around current goals, binding constraints, decisions and reasons, verified state, failed approaches, unresolved work and superseded information. Recent evidence wins over conflicting older text. Preserve the active request and the existing verbatim user-message guarantee where required. Count any exact retained text in the budget. If it cannot fit, surface the conflict explicitly instead of silently relaxing the guarantee.

Prepare consolidation in advance when projected blocks justify it. Its identity must include the previous summary and the exact ordered observation inputs. If a worker window is smaller, use legal smaller batches and bounded intermediate passes. A partially complete consolidation is disposable. Never publish just the observations when their activation also requires consolidation.

## 4. Make one deterministic decision before inference

~~~text
drain ready results, discard stale or invalid candidates
measure the current complete request and resolve effective budgets
if host owns compaction:
    return unchanged request if safe, otherwise report capacity to host
if mandatory pressure, explicit compact or a layer threshold is reached:
    find the smallest useful contiguous rewrite meeting the target
    promote missing required work and await within deadline
else if cache is known cold and at least one useful normal batch is ready:
    consider only a fully ready rewrite preserving the recent target
else:
    keep current revision
if a rewrite is proposed:
    include any required consolidation in the same proposal
    revalidate source identities and render with the latest tail
    check final size, legal message order and coverage
    durably commit and publish once, or retain the old revision
check actual request fits before dispatch
~~~

A smaller budget can require consolidation even without new raw history. If only the optional work fails, continue unchanged when safe. At hard capacity, use the existing safe reduction path or return an explicit error. Never loop on an identical rejected request. Bound recovery by time, available worker budget and strict size reduction.

Treat unknown cache state as warm. Only use reliable provider signals, a known prefix change or a model switch for optional early activation. Never wait solely to exploit a possible cache miss. Keep system and tool definitions byte-stable. Preserve the expected first user instruction and skills blocks exactly once. Render historical summary and observations as explicitly labeled historical data below trusted instructions, then the raw suffix. Do not upgrade historical text to system authority or create a synthetic tool result. Revalidate reasoning signatures, provider continuation IDs and linked messages after rewrites.

## 5. Persistence, cancellation and cost

- **Atomicity.** Add a versioned activation payload to a single journal step containing the compatible rendered-history replacement and coverage metadata. Reference text already in the step by stable block positions and checked digests where possible. Avoid a second transcript. Flush preceding source records and the activation through a durability barrier before exposing the new revision. With no store, swap the validated state in memory.
- **Recovery.** Replay the last complete valid activation and later raw suffix. A torn final record recovers the prior state. Reject a corrupt complete record. On ambiguous write or sync failure, stop further writes and reconcile under the exclusive lock before retrying. Never append a competing activation for the same revision. Test old readers against a fixture. If they cannot safely update the new format, require an explicit version gate before enabling writes.
- **Concurrency.** Accept later appends when the selected prefix still matches. Reject changed source bytes, rollback, stale revision, generation mismatch and wrong session. Reset advances the generation and clears all layers without summarizing. Cancel invalid work on model change, reset or close. Close drains only required journal writes and releases worker handles within a deadline.
- **Budgets.** Reserve estimated worker cost before dispatch. Charge actual usage once, including discarded work, separately from primary usage in diagnostics. Preserve cumulative totals on resume. Do not start new work after a turn budget closes. A worker may finish across a turn boundary only with explicit session-level authorization and a bounded reservation. Default to cancellation otherwise. Use the same approved provider and credentials unless the operator explicitly chooses another permitted model.
- **Oversized inputs.** Apply existing output caps before grouping. Keep tool IDs and outcomes linked. Reduce a worker batch at whole-group boundaries. If a single group still cannot fit, use a declared safe representation with a retrievable reference where available or report the limit. Reject canceled, truncated, empty, malformed, oversized or non-progressing worker responses.
- **Telemetry.** Record generation, revision, reason, ranges, layer sizes, stale discards, worker duration, time blocked before inference, cost and provider cache usage where available. Use opaque session identifiers. Keep prompts, summaries, credentials and tool bodies out of routine logs.

## 6. Optimize cost per successfully completed task

Use total spend across **all attempts divided by the number of accepted task completions** as the primary economic measure. Include failed attempts, retries and abandoned speculative work. Report the success rate alongside it. A run with zero successes fails the evaluation. Compare identical workloads and acceptance checks at comparable quality and latency.

- Account separately for billed uncached input, cache reads and writes, outputs, reasoning where separately billed, worker calls, extra model rounds, repeated tool work and external retrieval fees. Avoid double counting provider totals. Preserve token and call counts when prices are unknown and label the monetary estimate incomplete.
- Give speculative work a configurable spend ceiling within the session budget. Reserve foreground capacity first. If prices are unavailable, enforce token and call caps. Skip optional work once those caps are exhausted. Mandatory capacity recovery must also respect the overall budget.
- Prefer deterministic reduction and prefix reuse when sufficient. Evaluate an explicitly approved smaller worker model against the same fidelity fixtures before enabling it. A lower token price can still increase task cost through lost constraints or repeated investigation.
- Compare short, tool-heavy and long-running sessions separately. Measure discarded worker spend and blocked time. If early work rarely activates, shorten the preparation lead or disable speculation for that workload. Keep activation deterministic and independent of speculative cost estimates.

### External evidence stays outside the three layers

The [optional provider ports](agent-ports.md#5-memoryprovider) belong to the implementer. Neither the observer nor the consolidator can call them. Local compaction works unchanged with neither provider configured. A host that supplies long-term memory can still rely on Sandcrab for session continuity.

Budget memory recall and knowledge reads against one bounded external allowance per turn, with limits on calls, tokens, time and spend. Deduct rendered evidence from available context exactly once. Prefer a short cited excerpt and targeted follow-up over inserting a full document. Do not repeat automatic recall on each tool round, retry or background job. Trim optional enrichment before forcing an otherwise unnecessary history rewrite. If required evidence cannot fit, surface that limitation.

Test a long session with both extensions disabled, each enabled separately, and both host-owned. Verify that reset cancels stale retrieval, compaction never triggers external writes, raw external payloads stay out of worker inputs, and disabling an extension leaves the session resumable.

## 7. Verification and rollout

Use scripted clients, a fake tokenizer, a controlled clock and small capacities. Assert on the request captured by the model client and the replayed journal. Simulate races with barriers rather than sleeps.

| Test | Required result |
|---|---|
| T01 Below threshold | Appends preserve the previous serialized prefix where framing permits. |
| T02 Preparation | Completed or duplicate jobs cause no live rewrite or duplicate coverage. |
| T03 Working threshold | Three batches activate in one revision with complete, disjoint coverage. |
| T04 Observation threshold | Oldest half and prior summary merge. Newer blocks and suffix stay identical. |
| T05 Coincident thresholds | No request or replay sees an intermediate observation-only update. |
| T06 Cache | Worker completion leaves bytes unchanged. Activation preserves unrelated prefix bytes. |
| T07 Append and rollback | New groups survive. A changed prefix invalidates its candidate. |
| T08 Reset and isolation | Old generations and foreign sessions cannot publish after reset. |
| T09 Failure | Inject worker failures and crashes before append, mid-record, after flush and before swap. Recover one complete revision. |
| T10 Capacity | Smaller model, larger tool catalog and worker limits all cause replanning or an explicit safe failure. |
| T11 Tool boundaries | Open caller calls, parallel results, images and oversized groups never produce an invalid transcript. |
| T12 Fidelity | After repeated cycles recover exact constraints, corrected facts, identifiers, unfinished commitments and verified results. |
| T13 Cold cache | Known cold can use ready work without waiting. Unknown cache follows normal thresholds. |
| T14 Resume | Resume reconstructs the same active request. A new session inherits nothing. |

Run the [agent regression suite](agent-ports.md#delivery-and-verification) plus host-owned modes, provider migration, manual compact, cancellation, full queues, rate limiting and exhausted budgets. Exercise CLI, ACP and HTTP. If an external runner owns the actual inference input, expose that limitation and leave compaction to the runner.

Ship in reviewable increments. First land baseline measurements and pure coverage tests. Then add a disabled preparation worker, followed by single-summary activation. Next land versioned replay and crash tests, then the observer and consolidator together behind a separate opt-in. Add cold-cache activation last, only after measuring cache behavior.

Before changing defaults, run at least one authorized long-session real-model evaluation with disposable data. Compare append-only where feasible, current synchronous compaction, background single-summary and layered memory on identical tasks. Measure task completion, constraint retention, repeated work, median and tail wait, time to first token, cache usage and total spend. Report regressions and the quality trade-off explicitly. Keep speculative work disabled if latency benefits do not justify its cost.

Rollback disables new preparation and drains or cancels jobs. Continue reading the last committed view and tail. Switching back to synchronous compaction must establish a fresh generation from that view, preserving existing coverage and avoiding double summarization. Never require deleting a session to disable the feature.
