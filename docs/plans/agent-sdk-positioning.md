# Sandcrab documentation and positioning rollout

Proposal for `epic/sandcrab-molting`, reviewed against `832cd57`. The audience is an application engineer deciding how much of an agent to build. Keep the Sandcrab name, crab mascot, shell imagery and existing package names. Change what we demonstrate first.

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

## What the branch supports

[The as-built design](../design/agent-ports.md) supersedes the [implementation plan](../agent-ports.md) for current behavior. The README and brief still lead with ephemeral sandboxes. The roadmap opens at 0.2.0. The agent package description still says minimal Claude CLI. The landing page reaches the agent after the guest protocol. Fix these together.

| User goal | Starting point | Boundary to show |
| --- | --- | --- |
| Run a coding agent | [crab](../crab.md), CLI or REPL | Native front end. Show backend selection, provider setup, first turn and resume. |
| Embed a session | [Rust engine](../../crates/sandcrab-agent/src/engine/mod.rs), EngineConfig, engine::start, Op and Events | Supply the model and executor. Configure storage explicitly for durable sessions. Front ends assemble features such as the skill catalog. |
| Integrate another process | crab acp or crab serve | Demonstrate editor permissions over ACP and a caller tool over Responses HTTP. Check each transport separately. |
| Run tools for an existing agent | sandcrab-sdk or @sandcrab/sdk via sandcrab server | The TypeScript client speaks the sandbox server API. Keep the agent HTTP API and sandbox server separate. |

### Two distinct ways to customize

1. **Rust composition.** Document each [port](../../crates/sandcrab-agent/src/ports/mod.rs) with its default, who constructs it, the public entry point if available, and the test proving substitution. SessionStore pairs a store with one writer through SessionStorage. SkillSource discovers authorized resources, with staging separate. AgentEngine and ContextProvider have native adapters, but engine::start_with is crate-private. Present those substitutions as internal architecture. MemoryProvider and KnowledgeProvider are independent, disabled by default, with Rust adapter or host ownership contracts. Trace production call sites before advertising any automatic recall, indexing or retrieval. No bundled long-term store or dynamic plugin loader.
2. **Host ownership.** Publish a matrix by CLI, ACP, serve and Rust with the exact setting, native behavior removed, host duty, errors and a test link. Start from [host mode](../design/host-mode.md) and [the guide](../crab.md#host-owned-features). Cover all ten names. Distinguish suppression, prompt changes, declarations and actual callbacks. A flag alone never installs an adapter.

Use three examples side by side. Native sessions journal and resume. With `--host-owned skills`, the host supplies instructions while Crab keeps the journal and compaction. With `--host-owned sessions,compaction`, the host must preserve history and bound future requests. Show the failed resume and manual compact cases. Verify the examples against each relevant front end. Explain that host tools run with host authority. Only `crab acp --host-sandbox` transfers isolation to the caller. Preserve its credential and filesystem warnings.

**Prerequisite.** Complete the [AgentBuilder plan](agent-builder.md) before launching the SDK positioning. Refresh the branch audit above against the public consumer tests and document only verified combinations.

## Delivery order

### 1. Prove the application story

- Add `docs/embedding.md` and an example compiled as an external Rust consumer. Use a small code review application throughout. Submit a request, observe ordered events, handle a tool and termination, close and resume the session. Show cancellation and errors. Provide a deterministic test with a scripted model and a separate opt-in real backend run. State what the fake skips.
- Extend the same example with an application-owned issue lookup. Show who authorizes it and returns the result. Keep credentials outside the guest. Show how a host could supply citable knowledge independently of cross-session recall.
- Add `docs/ownership.md` for the two matrices above. Link every row to a public example or mark it internal, declaration only, or planned. Reconcile the guide’s grouped “change nothing” row with extension conflict checks. Keep command syntax in the guide.
- Add a session lifecycle illustration. Distinguish conversation history, the current model request, durable workspace files and external records. Show what survives sandbox teardown, process restart and a new session. Explain tool discovery, result sizing, prefix reuse, reserves, compaction costs and usage accounting. Link [agent measurements](../bench/agent-baseline.md). Keep [background compaction](../background-compaction.md) and observational memory labeled as proposals. Background journal flushing is already implemented.

**Exit test** — A fresh consumer can run the example without private APIs and explain which component saves history, executes each tool and pays for summary inference.

### 2. Align repository entry points and reference material

| Surface | Change |
| --- | --- |
| README.md, BRIEF.md | Lead with the promise, diagram, four paths and a tested first success. Preserve the execution quickstart and isolate commercial aspirations in future work. |
| docs/ROADMAP.md, AGENTS.md, CLAUDE.md | Refresh current status and handoff, retain dated milestones, distinguish branch features from released packages. Keep security invariants intact. Check the CLAUDE pointer. |
| docs/agent-ports.md, docs/design/, docs/background-compaction.md | Add status and successor links, reconcile prerequisites and preserve original decisions. Keep one authoritative as-built port map. |
| crates/sandcrab-agent/README.md, Cargo descriptions, crate and module rustdoc, CLI help, packaging | Replace minimal Claude-only framing. Link public examples and provider support. Check install instructions, feature flags and the 0.5.x binary alias. |
| docs/crab.md, docs/crabagent.md, docs/sandcrab-agent.md | Keep the command reference searchable. Route old names to the canonical guide and preserve inbound links. |
| docs/cli.md, hosting.md, server.md, protocol.md, cloud-vercel.md, template-pins.md, sdk-typescript.md and sdk/typescript/README.md | Add entry links and one backend-by-interface table. Check platform, feature, mount, networking and isolation limits. Resolve the README’s upload-only Vercel claim against the verified base image run. |
| docs/ci.md, docs/bench/, templates, examples and remaining tracked prose | Audit for outdated product claims and stale commands. Keep benchmark provenance, release history, review reports, ADRs, fixtures and vendor material intact. Record intentional historical matches in review. |

**Exit test** — Starting from GitHub, rustdoc or the TypeScript README, readers reach the appropriate working example within two links. No command silently changes isolation or implies every backend works through every interface.

### 3. Rebuild the website around one session

Edit [landing source](../site/landing-src/index.html), CSS, metadata, accessible text and the scroll narrative together. Preserve station IDs or add anchor aliases. Keep the coral crab and teal shell recognizable. Use the shell for execution and a separate visible session timeline for continuity. Pair every animation with readable static text and a reduced-motion view.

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

### 4. Bring every static page along

- `docs/site/index.html` becomes **docs.html** on Pages. Make it the task-based directory, with integration paths, ownership, session economics and operator references.
- `walkthrough.html` follows the review request through application, session, model, tool and guest source files. `presentation.html` opens with the product use case and closes with integration choices. Check slide counts, keyboard navigation, speaker notes and data under `presentation/`.
- `benchmarks.html` and `bench-report.html` retain backend measurement scope. Update framing and navigation, link agent baselines and check generated sections against their scripts. Preserve measured data.
- Audit `3d/index.html`, `3d/render.html` and kit documentation for titles, credits and links. Preserve rendering utilities. Rebuild `landing/index.html` and hashed assets from source. Keep social previews, page titles, descriptions, favicon, repository links and navigation consistent.
- The local untracked `docs/plans/session-context-memory-spec.html` is a planning artifact outside Pages. Leave it untracked and separate from the launch.

### 5. Verify and publish

1. Recheck the branch against the intended release. Run the external example, agent library and integration tests, rustdoc checks and prefix-budget tests. Check links, fragments, old names and stale descriptions across tracked Markdown, MDX, HTML, manifests, JS and Rust comments. Review the diff for unintended API or benchmark changes.
2. Run `npm ci && npm run build` in `docs/site/landing-src`. Stage intended files in Git before previewing. From the repo root run `scripts/build-pages.sh "$(mktemp -d)/site"` and serve the output under a repository subpath. The script copies tracked files only, rewrites Markdown links to GitHub main and promotes the built landing page to the root. Verify branch-only links against the planned merge tree. Check every CTA, nested asset and legacy anchor.
3. Check narrow mobile and desktop, keyboard and touch, reduced motion, WebGL unavailable, code overflow, contrast and social previews. Require a readable first screen and functioning documentation links without animation.
4. Split review into examples and ownership, repository docs, landing source plus build, and companion pages. Add one change fragment per notable PR per [conventions](../../changes/README.md). Run formatting, Clippy and `node scripts/changelog.mjs check` before shipping. Merge linked guides before the Pages deployment. Verify deployed routes and propose matching GitHub About copy and topics to the maintainer.

**Launch check** — Ask one application developer to embed a session, one host integrator to take over skills while retaining native compaction, and one runtime user to run a tool without Crab. Each should be able to identify the trust boundary and find a working path without reading a design proposal.
