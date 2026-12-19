# Sandcrab documentation and positioning rollout

## Orchestration flow

**Planning only.** Each ID below is one assignable task. Start from `epic/sandcrab-molting` at `de68e25` or a descendant. The public builder has landed. The work here documents the existing SDK and changes how developers discover it.

~~~text
A01  Audit claims and freeze guide paths
  |
  +-- B01  Offline example -----+
  +-- B02  Ownership -----------+--> C01 Embedding (B01 + B02 + B04)
  +-- B04  Session costs -------+
  |                                C02 Crab reference (B02 + B04)
  +-- B03  Execution --------------> C03 Operator and SDK references
  +-- B05  Brand and routes -------> C04 Pages checks, C05 Landing motion
  +-- B06  Project direction        B03 + B04 + B05 --> C06 Benchmarks and 3D
  +-- B07  Package descriptions

C01 + C02 + C03 + B05
  |
  +-- D01  README
  +-- D02  Docs hub -------+
  +-- D03  Walkthrough ----+-- with C06 -------> E01 Sync static navigation
  +-- D04  Presentation ---+
  +-- D05  Landing copy ------ with C04 + C05 -> E02 Build landing and screenshots

B06 + B07 + D01 + E01 + E02
  |
  F01  Stage and verify integrated site
  |
  +-- G01  Rust and documentation checks --+
  +-- G02  Browser and accessibility ------+--> H01 Resolve findings and hand off
  +-- G03  Product and trust review -------+
~~~

**Use this table for scheduling.** The diagram groups related work. The table lists every direct prerequisite. An ID is ready when its prerequisites have passed review and their changes are present in the worker’s checkout. Tasks in a row can run concurrently. Start a ready task immediately, even if other tasks in the previous row are unfinished.

| Tasks | Direct prerequisites | Scheduling rule |
| --- | --- | --- |
| A01 | None | One coordinator establishes the baseline. |
| B01, B02, B03, B04, B05, B06, B07 | A01 | Seven independent owners. Prioritize B01, B02, B03 and B05 if slots are scarce. |
| C01 | B01, B02, B04 | Use the example that actually ran. |
| C02 | B02, B04 | One owner for the guide and legacy stubs. |
| C03 | B03 | One owner for execution references. |
| C04, C05 | B05 | Separate staging code from animation code. |
| C06 | B03, B04, B05 | Preserve the benchmark data. |
| D01, D02, D03, D04, D05 | C01, C02, C03, B05 | Five independent narratives use the same reviewed guides. |
| E01 | C06, D02, D03, D04 | Single writer for shared HTML regions. |
| E02 | C04, C05, D05 | Single writer for generated landing assets. Run alongside E01. |
| F01 | B06, B07, D01, E01, E02 | Merge all branches first. Use one clean staging directory. |
| G01, G02, G03 | F01 | Read-only reviews of the same revision. |
| H01 | G01, G02, G03 | One coordinator closes findings and prepares release notes. |

### How to delegate one task

Send the worker the common brief below, its task card and the reports from its prerequisites. Give it a separate worktree or branch. The coordinator owns the integration branch. Share a Cargo target directory, serialize expensive builds and check disk space before them. Never run generators in another worker’s checkout.

~~~text
Implement only <ID> in docs/plans/agent-sdk-positioning.md.
Base revision: <reviewed revision containing prerequisites>.
Read AGENTS.md, BRIEF.md and docs/ROADMAP.md first.
Read the common brief, your card and these prerequisite reports: <reports>.
Change only the files listed under Own. Report cross-file issues to the owner.
Run the card checks. Return paths, changed anchors, commands and outcomes,
unverified claims, follow-up owner and the revision to integrate.
Do not deploy, push, publish packages or change agent behavior.
~~~

For a failed check, return the smallest reproducer and the ID that owns the source. Reopen that card, then repeat affected generation and verification. Keep task status in the orchestrator’s tracker so workers never edit this plan concurrently. Each implementation card should produce one reviewable change. Read-only cards return a report.

## Common brief

**Audience.** An application engineer needs to decide which services to adopt and which to keep in the application. Also serve a developer trying the CLI, an editor or HTTP integrator, and an operator who already has an agent. Retain the Sandcrab name, coral mascot, teal shell, package names and existing URLs.

## The promise

> **Build agents into your Rust application.**
>
> Sandcrab pairs a modular agent with a portable execution environment. Start with Crab’s native loop, sessions, skills and context management. Let your application take responsibility for the parts it already handles. Already have an agent? Use the execution layer on its own.

Use **“Sandcrab is an open-source Rust SDK for building agents and running their tools”** as the short description. Use `crab` for the command. Name the crate beside each Rust example. Today the agent library lives in `sandcrab-agent` and the execution SDK lives in `sandcrab-sdk`. Keep “Ephemeral environments, persistent work” as the workspace story.

The first screen should offer **Embed the agent** and **Try crab**. Keep **Use the sandbox SDK** visible beside them. The first diagram should answer who owns state and where code runs.

~~~text
Application ─ Rust library / ACP / Responses HTTP ─ session
    │                                              ├─ turn loop → model
    │                                              ├─ journal, context and skills
    └─ caller tools ← call / result ────────────────┤
                                                   └─ sandbox tools → crabd → workspace
~~~

Show a separate arrow from an application with its own loop directly to the execution SDK. Label external memory and knowledge alongside the application. Show the ACP host isolation exception beside the diagram.

### Shared example and vocabulary

Use one example everywhere. A code review application asks an agent to inspect a change, consult the team’s review policy and return a recommendation. The application answers an issue lookup. A guest file read happens only in the sandbox variant. An optional knowledge provider returns attributable policy text. An optional memory provider recalls the reviewer’s preferences. Show exactly which interactions each example actually runs.

| Term | Meaning to preserve |
| --- | --- |
| Sandcrab | Rust agent SDK and portable execution environment. An application can adopt either layer. |
| `sandcrab-agent` | Rust library containing `AgentBuilder`, the session engine, ports and adapters. |
| `crab` | Coding agent command, including `crab acp` and `crab serve`. |
| `sandcrab-sdk`, `sandcrab server`, `@sandcrab/sdk` | Rust execution SDK, sandbox daemon and TypeScript sandbox client. |
| Session | Ordered conversation, usage, tools and context policy. Builder sessions start unsaved. CLI persistence has its own defaults. |
| Workspace | Files whose lifetime can outlast a sandbox. Restoring a journal does not restore a running process. |
| Provider injection | Application supplies Rust implementations at assembly. |
| Host ownership | An explicit ownership decision with feature-specific behavior. Some flags only declare intent. |
| Memory and knowledge | Independent, optional scoped reads. Memory supplies leads. Knowledge supplies attributable sources. The host or adapter owns persistence. |

### Evidence and scope

Read [the implemented design](../design/agent-ports.md), [builder](../../crates/sandcrab-agent/src/builder.rs), [session assembly](../../crates/sandcrab-agent/src/builder/session.rs), [mixed-provider test](../../crates/sandcrab-agent/tests/builder_engine.rs), [extension tests](../../crates/sandcrab-agent/tests/builder_extensions.rs) and [host mode](../design/host-mode.md). The [builder plan](agent-builder.md) and [original port plan](../agent-ports.md) explain intent. Prefer public code and passing examples when they differ.

- `engine::start_with` remains internal. Applications use `AgentBuilder`. A custom engine opts into supervised session services and uses `TurnCx::step`. Each step includes model and tool work. Keep session-owned events, accounting and journal writes visible in the explanation.
- Show three execution choices, `sandbox(spawner)`, `executor_factory(...)` and `without_tools()`. The last choice still allows caller tools and provider reads. A custom executor has application-defined isolation.
- Keep shipped releases, implementation on this branch and proposals distinct. Label [background compaction](../background-compaction.md) and observational memory as proposals until verified. No automatic long-term retention, dynamic plugin loader or bundled database claim.
- Preserve security warnings, license and historical evidence. Leave released changelogs, ADRs, review records, vendor code, old plans, fixtures and raw benchmark data intact. Exclude the untracked `docs/plans/session-context-memory-spec.html` from the site and Git.
- Keep generated output changes with their generator step. Preserve existing anchors with aliases where sections move. Avoid dependency additions, API changes, package renames and new release promises.

## A. Establish the baseline

### A01 — Audit current claims and freeze destinations

**Own** the kickoff report only. No repository edits.

1. Record `git rev-parse HEAD`, branch, dirty paths, latest release in `CHANGELOG.md` and branch-only changes in `changes/`. Verify builder availability against the release tag before recommending an install command.
2. Inventory tracked Markdown, MDX, HTML, package descriptions, CLI help, rustdoc introductions, site JS, screenshots and build generators. Search for “ephemeral sandbox manager”, “minimal”, “Claude”, “crabagent”, “sandcrab-agent”, “proof of concept”, “upload mode only” and old version numbers. Classify each match as current, stale, historical or generated.
3. Assign each live surface to one card. For a missing surface, add it to exactly one owner’s handoff. Record the source and public URL of every HTML page. Record current station IDs and inbound links before editing.
4. Freeze the new guide paths below. Record each material claim with its evidence path, status, interface and caveat. Send every worker the same report.

**Pass** when all tracked surfaces have a disposition, the install source is identified and the coordinator can distinguish supported Rust calls from CLI, ACP, HTTP and TypeScript behavior.

## B. Produce independent source material

### B01 — Executable application example

**Own** `crates/sandcrab-agent/examples/review_session.rs` and, if needed, `crates/sandcrab-agent/tests/review_session.rs`. Leave existing builder tests and examples intact.

1. Use only public imports. Use `ScriptedLlm`, `MemorySessionStore`, a caller tool named `issue_lookup` and `without_tools()`. Use synthetic data and no service keys. State which calls are simulated.
2. Build once, start with a stable application scope, submit a review prompt and consume events. On `ToolCallWaiting`, validate the tool name and input, answer the exact call ID and handle errors. Check the terminal outcome. Close and wait for `Closed`.
3. Check access to the saved ID in the example host. Resume with matching scope and `authorize_resume(id)`. Assert earlier history is present. Demonstrate cancellation or point to an executable cancellation test. Bound waits so a broken caller loop fails visibly.
4. Run `cargo run -p sandcrab-agent --example review_session`. Return the actual short output and a copyable excerpt with imports. Keep the full file as the source of truth.

**Pass** when the offline run uses no sandbox, provider account or network, performs exactly one caller lookup and proves resume. Do not describe the fake store as surviving a process exit.

### B02 — Capability and ownership matrix

**Own** new `docs/ownership.md`. Reserve headings `Rust composition`, `Host-owned features` and `Mixed ownership`.

1. Map `LlmClient`, `ToolExecutor` and all six ports. Give the exact builder method, default, shared versus per-session lifetime, session inputs, conflict and source/test link for each. Include `engine_factory`, `context_factory`, optional skill staging and its cleanup.
2. Make a second table for isolation, browser, skills, delegation, memory, knowledge, compaction, sessions, approvals and MCP. Check CLI, ACP, serve and Rust separately. For each cell distinguish unsupported, declared, suppressed and executed. Show what the host must supply and what fails on conflict.
3. Work through native behavior, host-owned skills with native sessions, and host-owned sessions plus compaction. Add one example with application memory and host knowledge. Explain why the reverse combination also works.
4. Trace `ports/extensions.rs` for tool names, required scopes, query limits, cancellation, evidence expiry, replay receipts and summary handling. Explain that queries and model quotations can persist. Keep credentials out of examples.

**Pass** when a reader can predict what runs, what is stored and what is rejected for each example. Verify against `tests/builder*.rs`, `host_mode.rs` and transport-specific entry points. No ownership flag may imply an automatic callback.

### B03 — Execution compatibility matrix

**Own** new `docs/execution.md`. Reserve headings `Choose an interface`, `Backends` and `Trust boundaries`.

1. Map the Rust agent, Rust sandbox SDK, sandbox CLI, sandbox server, TypeScript client, ACP and Responses service to their protocols and configuration paths. Distinguish commands that choose a platform default from APIs requiring explicit configuration.
2. For Docker, Firecracker, libkrun and Vercel record supported host targets, build features, selection method, reported isolation, mount model, network limits and tested combinations. Check each interface against its parser and backend capabilities. Mark unknown combinations unverified.
3. Trace guest tools through `crabd`, host MCP tools, caller tools, injected executors and ACP-only `--host-sandbox`. Preserve proxy-token, inherited-environment, filesystem and read-only limitations. Explain shared-kernel Docker and the absence of silent backend fallback.
4. Reconcile Vercel upload and base-image verification with the [operator guide](../cloud-vercel.md) and existing review results. Do not initiate paid runs.

**Pass** when each matrix row links to primary evidence and a setup guide. Readers must be able to select an execution-only route without starting Crab.

### B04 — Session lifecycle and token costs

**Own** new `docs/sessions.md`. Reserve headings `What survives`, `Context budget` and `External evidence`.

1. Draw one turn from prompt through model, tools, step acknowledgement, usage, journal and terminal event. Show the lazy execution path and what happens on cancel.
2. Compare unsaved, memory-backed, file-backed and host-owned sessions across close, restart, resume and a new session. Separate history, active request view, workspace files, live processes, memory and knowledge.
3. Explain deferred tool discovery, result caps, stable prefix, output reserve, compaction triggers, summary inference costs, retries and failure behavior. Distinguish background journal flush from proposed background compaction.
4. Link [agent measurements](../bench/agent-baseline.md). Give units, workload and limits for any number. Explain when to prefer a smaller prompt or a host-managed context. Keep sandbox startup benchmarks separate.

**Pass** when the survival table agrees with B01’s intended lifecycle and no unmeasured savings or automatic cross-session recall are promised.

### B05 — Freeze site labels and routes

**Own** a design handoff only. No edits to HTML, CSS or scripts.

1. Specify navigation labels and destinations for Home, Walkthrough, Benchmarks and Docs. Use the staged docs hub for Docs. Give the GitHub repository a distinct link.
2. Map **Embed the agent** to `docs/embedding.md`, **Try crab** to `docs/crab.md#zero-config-start` and **Use the sandbox SDK** to `docs/execution.md`. Provide source-relative and staged URLs for every call to action.
3. Inspect `scripts/build-pages.sh`, `scripts/site-chrome.py`, landing Vite config and the Pages workflow. Document the root, nested landing copy, `docs.html`, repository subpath and GitHub Markdown rewrite rules.
4. Freeze the nine station keys, their order, text side and expected illustration. Specify short mobile labels, light/dark contrast and the static fallback for each. Preserve the existing visual identity.

**Pass** when C04, C05 and D05 can implement their parts using the same route and station table without editing each other’s files.

### B06 — Internal project direction

**Own** `BRIEF.md`, `docs/ROADMAP.md`, `AGENTS.md` and the `CLAUDE.md` pointer only if broken.

1. Update mission and current status. Separate the modular agent, portable execution, self-hosting and future commercial work.
2. Add the shipped builder and six ports to the crate map and current handoff. Keep security invariants and dependency boundaries unchanged. Retain dated milestones as history.
3. Link to the implemented design and new guides. Preserve existing engineering commands and backlog items. Do not change contributor permissions.

**Pass** when the opening paragraphs agree on the product and a reviewer can distinguish released, branch-only and proposed behavior.

### B07 — Package discovery and rustdoc

**Own** current Cargo package descriptions, crate-level rustdoc introductions, package metadata and packaging summaries assigned by A01. Leave the agent README to C01 and the TypeScript README to C03.

1. Describe each package’s own responsibility. Remove stale Claude-only and minimal-demo descriptions. Keep package names, binary aliases, features, versions and environment variables unchanged.
2. Link agent rustdoc to the public builder, session options and offline example. Link runtime rustdoc to explicit backend selection. Avoid advertising a TypeScript agent builder.
3. Run `cargo metadata --no-deps --format-version 1` and `cargo doc --no-deps -p sandcrab-agent -p sandcrab-sdk`. Compare warnings to baseline.

**Pass** when descriptions match exported capabilities and the diff contains no runtime behavior or dependency changes.

## C. Turn the evidence into guides and build support

### C01 — Rust embedding tutorial

**Own** new `docs/embedding.md` and `crates/sandcrab-agent/README.md`.

1. Lead with prerequisites, verified dependency source, B01’s run command and expected result. Use headings `First session`, `Caller tools`, `Resume` and `Replace a provider`.
2. Walk through the tested code in execution order. Identify everything shared across opens and everything created per session. Cover failed startup, terminal errors and cleanup.
3. Show a minimal change for a file store, a custom context factory and the [memory example](../../crates/sandcrab-agent/examples/memory_provider.rs). Link to B02 for the complete matrix and B04 for journal semantics.
4. Add a separate opt-in sandbox path with explicit prerequisites. Point to verified real-backend commands and label any unrun path. Keep the application example offline by default.

**Pass** when a reader can run the example from a fresh checkout and replace one dependency using public imports. The crate README links to this guide before CLI details.

### C02 — Command, editor and HTTP integration

**Own** `docs/crab.md`, `docs/crabagent.md` and `docs/sandcrab-agent.md`.

1. Preserve the zero-config anchor. Lead with install, credentials, selected backend, first task and resume. State filesystem and network consequences before commands.
2. Add separate ACP and Responses paths with one request lifecycle each. Show permission handling, caller tool round trips, transport security and provider restrictions where supported.
3. Reconcile host-owned feature wording against B02. Link session details to B04. Keep flag syntax and precedence here. Preserve old guide URLs and redirect readers to canonical sections.

**Pass** when command spelling matches CLI help and legacy links still reach the right content. Never infer HTTP support from a CLI flag.

### C03 — Execution-only references

**Own** `docs/{cli,hosting,server,protocol,cloud-vercel,template-pins,sdk-typescript}.md`, `sdk/typescript/README.md` and current operator examples assigned by A01.

1. Add a short “Use this when” introduction and link to the correct B03 row. Preserve deep links and versioned wire examples.
2. Trace one Rust sandbox lifecycle and one TypeScript server lifecycle through setup, mount, execution, persistence and cleanup. Include prerequisite checks and expected failures.
3. Verify template pin terminology, backend requirements, provider costs and synced mount limitations. Keep the sandbox server distinct from `crab serve`.

**Pass** when both execution paths work independently of the agent docs and every capability claim agrees with B03.

### C04 — Pages staging and automated route checks

**Own** `scripts/build-pages.sh`, a small route test under `scripts/`, `.github/workflows/pages.yml` only if required, and `docs/ci.md`.

1. Add fixtures for the source hub, promoted landing, nested landing, Markdown fragments, local assets and a repository subpath. Capture the current failure where promotion only rewrites the benchmarks link.
2. Implement the B05 route table. Rewrite only known local destinations. Preserve external links, query strings, hashes and nested asset URLs. Ensure a static page’s home link targets the canonical root. Keep the nested landing URL usable.
3. Check that tracked inputs alone produce the expected site. Document that GitHub Markdown URLs target main and that the script deletes its output directory before staging.
4. Run the fixtures independently of the unfinished pages. Give F01 the exact checker command and expected exit status.

**Pass** when valid fixtures pass, a deliberately broken local URL fails with its source path, and no new deployment trigger publishes the feature branch.

### C05 — Landing motion, layout and fallback

**Own** `docs/site/landing-src/src/{main.js,narrative.js,style.css}`. Coordinate any new selector with D05 through the B05 handoff.

1. Map the frozen stations to the existing scroll timeline. Keep the crab and shell. Show a continuing session as the shell changes, and distinguish application work from guest execution.
2. Reserve space for the longest code and hero copy. Preserve the text side, reverse scroll behavior and resize handling. Avoid canvas overlap at mobile widths.
3. Render readable content before JavaScript initializes. Honor reduced motion and recover from unavailable WebGL. Preserve keyboard focus and text selection.

**Pass** when the existing source page still renders with each mode. G02 checks final copy. Do not regenerate the landing bundle here.

### C06 — Evidence pages and 3D utilities

**Own** `docs/site/{benchmarks,bench-report}.html`, `docs/site/3d/{index.html,render.html,README.md}`, `docs/bench/README.md` and benchmark generators only for generated copy.

1. Identify generated regions in `scripts/bench-tldr-data.py` and `scripts/bench-report-data.py`. Change narrative outside those regions where possible. Preserve shared header and footer markers.
2. Label measured workloads, hardware, dates and units. Link B04 for agent context costs and B03 for supported backends. Preserve every measured value and qualification.
3. Check titles, navigation, credits and asset paths in the 3D utilities. Retain existing renderer behavior. Leave vendor code untouched.

**Pass** when benchmark data is unchanged and the utilities still load. Do not run new benchmarks for a copy change.

## D. Write the five public entry points

Each owner links to the canonical guides. Keep summaries local and reference the detailed matrices. Leave shared header and footer marker contents to E01.

### D01 — Repository front door

**Own** root `README.md` only.

1. Replace the opening with the common promise, mascot and three primary actions. Add a four-row chooser for Rust embedding, CLI, ACP/HTTP and standalone execution.
2. Show B01’s tested first success, the ownership diagram and a link to the full example. Explain defaults and a single override before the detailed backend material.
3. Preserve the sandbox quickstart, installation caveats, existing anchors, license and security warnings. Update status and remove conflicting duplicate descriptions.

**Pass** when all four readers can find a working guide within two clicks and no dependency snippet points at an unreleased package version.

### D02 — Documentation directory

**Own** `docs/site/index.html`, published as `docs.html`.

1. Group cards under Build an agent, Run Crab, Integrate a host, Run tools and Operate Sandcrab.
2. Link every new guide, the command reference, backend setup, protocol, walkthrough, deck and measurements. Give each card an outcome and prerequisite.
3. Label proposals separately. Update title, description and keyboard reading order.

**Pass** when every new guide is discoverable here and no hub link loops back to the landing page unexpectedly.

### D03 — Repository walkthrough

**Own** `docs/site/walkthrough.html`.

1. Follow B01 from application code to builder, scoped session, engine step, model and caller result. Then show the optional guest execution branch.
2. Link symbols to source paths. Explain the single journal writer, cancellation, context budgeting and evidence receipts. Give the execution-only path its own starting point.
3. Update local navigation, captions, source counts and diagram labels. Preserve old fragment destinations.

**Pass** when every source link resolves and the walkthrough labels which paths the example simulates.

### D04 — Presentation

**Own** `docs/site/presentation.html` and `docs/site/presentation/{deck.js,world.js,extract-data.py,data.js}`. Leave screenshots to E02.

1. Sequence the deck around the app problem, first session, provider substitution, ownership, execution choices, measured evidence and next actions.
2. Replace outdated speaker notes, labels and diagrams. Check slide totals, progress indicators, keyboard controls, deep links and projection readability.
3. Inspect `extract-data.py` before touching `data.js`. Change the source of generated claims and regenerate only when required. Report the source revision for any counts.

**Pass** when every slide advances and reverses correctly and the closing links lead to the same guides as the README.

### D05 — Landing copy and semantic HTML

**Own** `docs/site/landing-src/index.html` and landing-specific metadata under `public/`. Keep station IDs, data attributes, heading IDs and positioning hooks synchronized with B05.

1. Apply the common promise and three actions above the fold. Update the landing-specific navigation, document title, description, social metadata, accessible names and fallback text.
2. Replace the sandbox-only snippet with a short tested B01 excerpt. Link to the complete source. Use the following station brief in order.
3. Keep existing fragment URLs usable. The final call to action should offer the same paths as the hero.

| Existing station | New narrative |
| --- | --- |
| hero | Product promise and three entry links. Show a host application asking for a review. |
| turn | Follow one request through model, tool, result and ordered events. Avoid implying a new sandbox on every turn. |
| sdk | Show the tested Rust agent example. Link the execution-only version. |
| workspaces | Tear down compute and show which files and session records remain. |
| backends | Compare explicit execution choices and limitations. Keep shared-kernel warnings visible. |
| tools | Contrast guest file access with the host issue lookup. Show one host ownership change and its consequence. |
| protocol | Show how ACP, Responses HTTP, the sandbox server and crabd connect to different callers. |
| crabagent | Let visitors try crab, resume and inspect usage. Keep the site's origin as a short credit. |
| start | Route to embedding, host integration, CLI and execution guides. Show release prerequisites. |

Move performance proof beside the capability measured. Keep backend startup numbers separate from agent context measurements. Use measured units, workload, date and limitations. Avoid extrapolating token savings into universal cost claims.

**Pass** when the page makes sense with scripts disabled and every example and link matches the approved guide. Leave build output to E02.

## E. Serialize writes to generated files

### E01 — Synchronize static navigation

**Own** `scripts/site-chrome.py`, `docs/site/assets/brand/brand.css` and generated header/footer regions in the five pages listed by the script.

1. Apply B05 labels and source routes. Update active states, home link, accessible labels and footer copy. Preserve page body changes from all D cards.
2. Run `python3 scripts/site-chrome.py`, then `python3 scripts/site-chrome.py --check`. Review marker-only changes. Run a second time and confirm the diff is stable.

**Pass** when all five pages agree and a second generation makes no changes. Never hand-edit a generated header.

### E02 — Build the landing and refresh screenshots

**Own** `docs/site/landing/`, `docs/site/assets/brand/landing-shot.webp` and `docs/site/presentation/landing-shot.webp`.

1. Integrate C04, C05 and D05. In `docs/site/landing-src` run `npm ci` and `npm run build`. Check output paths and remove obsolete generated hashes only after confirming nothing references them.
2. Inspect both screenshot consumers. Refresh stale captures from the built landing at their existing aspect ratios. Preserve the mascot and avoid loading frames.
3. Rebuild and compare output. Include generated assets in the handoff. Exclude dependencies and local preview files.

**Pass** when a clean build reproduces the page and both screenshot references resolve.

## F. Integrate once

### F01 — Validate the exact Pages artifact

**Own** the integration checkout and temporary preview. No independent copy changes.

1. Merge reviewed cards in dependency order. Confirm all intended generated outputs are tracked with `git ls-files`. The staging script reads tracked paths. Use a clean checkout of the combined revision.
2. Run the following from the repository root. Share the URL, revision and route-check results with G01–G03.

~~~sh
python3 scripts/site-chrome.py --check
preview=$(mktemp -d)
scripts/build-pages.sh "$preview/sandcrab"
python3 -m http.server 8000 --bind 127.0.0.1 --directory "$preview"
~~~

3. Run C04’s checker. Start at `http://127.0.0.1:8000/sandcrab/`. Check `docs.html`, nested landing, walkthrough, presentation, both benchmark pages and both 3D pages. Resolve GitHub main links against the local merge tree before publication. Check fragments and case-sensitive paths.
4. Record broken links by source owner. Send staging defects to C04, generator defects to E01 or E02 and body errors to the relevant page owner.

**Pass** when the staged route inventory matches A01 plus the new destinations, all local assets load and no link depends on an unpublished local file.

## G. Verify the same revision in parallel

### G01 — Code and documentation checks

**Own** verification report only. Use the repository’s disk and shared-build guidance. Run the commands below and C04’s checker. Capture summaries, opening detailed logs only for failures.

~~~sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test -p sandcrab-agent --test builder --test builder_engine --test builder_extensions
cargo test -p sandcrab-agent --doc
cargo test -p sandcrab-bench agent::budget
cargo run -p sandcrab-agent --example review_session
cargo run -p sandcrab-agent --example memory_provider
node scripts/changelog.mjs check
git diff --check
~~~

Compare rendered snippets to their compiled examples. Check Markdown links, legacy anchors and A01’s stale-claim list. **Pass** when each command has a recorded outcome and every remaining match is explained. Separate baseline failures from changes introduced here.

### G02 — Browser and accessibility checks

**Own** verification report and temporary screenshots only.

1. Test the staged root and hub at 375, 768 and 1440 pixels wide. Test every companion page at mobile and desktop sizes.
2. Verify keyboard focus, skip links, tab order, anchor scrolling, touch navigation, reverse scrolling, code overflow, theme contrast and slide controls.
3. Repeat the landing with reduced motion, JavaScript disabled and WebGL unavailable. Inspect missing resources, console errors, page titles and social previews.

**Pass** when each route has a result and every failure lists URL, viewport, mode, expected behavior, observed behavior and source owner.

### G03 — Independent product and trust review

**Own** review report only. Start from the rendered entry points without consulting the plan’s instructions for completing the tasks.

1. Find and run the offline Rust path. Identify which data survives restarting the process.
2. Find how to hand skills to the host while retaining native compaction. Identify who answers a caller tool and who controls access to memory.
3. Find an execution-only path and identify its isolation and persistence limits. Check the ACP host isolation warning and cloud cost caveats.
4. Verify that release availability, proposal status and measurement claims match A01. Flag any unqualified “all backends”, “secure”, “persistent” or cost promise.

**Pass** when each reader can reach the relevant guide within two links and explain the trust boundary correctly.

## H. Close the rollout

### H01 — Resolve findings and prepare release handoff

**Own** integration report and a single change fragment per applicable PR under `changes/`, following [the repository conventions](../../changes/README.md).

1. Route failures back to the original owner. Repeat E01 after shared navigation changes and E02 after landing changes. Restage at F01 and rerun affected reviews on the final revision.
2. Compare the final inventory to A01. Record changed paths, preserved historical references, new anchors, screenshots, example outcomes, known limitations and rollback revision. Stop the preview server and remove only its temporary output.
3. Prepare a merge order with linked guides available before the Pages deployment. Include proposed GitHub About text and topics for maintainer review. Leave deployment, repository settings and package publication to a separately authorized release.
4. After an authorized deployment, recheck the canonical root, docs hub, three main actions and Markdown links on main. If promotion breaks routing, revert the affected site change and its generated output together.

**Done** when all three reviews cover the same final revision, each current surface has an owner and disposition, and the release handoff identifies any remaining external action.
