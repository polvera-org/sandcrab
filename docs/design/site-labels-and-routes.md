# Site labels, routes and stations

Design handoff for card **B05** of
[the agent SDK positioning rollout](../plans/agent-sdk-positioning.md). It freezes the
navigation labels, the destinations of the three primary actions, the routing rules the Pages
build exercises and the nine landing stations. It changes no HTML, CSS or script.

| | |
| --- | --- |
| Frozen at | `347169c` (branch base), 2026-12-18 |
| Baseline audit | A01 kickoff report (`a01-kickoff.md`): current station IDs, inbound fragments, surface dispositions |
| Implements from this | **C04** staging and route checks, **C05** landing motion, **D05** landing copy and semantic HTML, **E01** shared chrome, **D02** docs hub, **E02** landing build, **F01** staging validation, **G02** browser and accessibility |
| Public origin | `https://sandcrab.polvera.org/` (confirmed by A01; no `CNAME` is tracked in `docs/site`, so the custom domain comes from repository Pages settings, not from this artifact) |

Authority: where this document and a script disagree, the script's current behaviour is
recorded as **current** and the required change is listed in the owning section (§2 for
navigation, §4 for routing). Station keys, section IDs and fragment IDs are frozen; copy
inside a station belongs to D05.

## 1. What is frozen

1. Navigation labels and destinations (§2): Home, Walkthrough, Benchmarks, Docs, plus a
   distinct GitHub repository link. Docs points at the staged docs hub (`docs.html`).
2. The three primary actions (§3): **Embed the agent**, **Try crab**, **Use the sandbox SDK**,
   with their source-relative and staged URLs.
3. The routing rules (§4): root, nested landing, `docs.html`, repository subpath, GitHub
   Markdown rewrite.
4. The nine stations (§5): key, order, text side, expected illustration, short mobile label,
   light/dark contrast note, static fallback.

Not frozen here: guide prose (C01, C02, C03), hub card grouping (D02), page bodies (D03, D04),
landing copy (D05), animation timing (C05), the footer note per page (E01 may keep a page-specific
override).

## 2. Navigation

### 2.1 Shared chrome (`scripts/site-chrome.py`, all five static pages)

The generated header and footer carry exactly these items, in this order:

| Order | Label | Staged destination | Source-tree form (`docs/site/`) | Current → required |
| --- | --- | --- | --- | --- |
| 1 | **Home** | `./` (canonical root, served as `index.html`) | `./` | `landing/index.html` → `./` |
| 2 | **Walkthrough** | `walkthrough.html` | `walkthrough.html` | unchanged |
| 3 | **Benchmarks** | `benchmarks.html` | `benchmarks.html` | unchanged |
| 4 | **Docs** | `docs.html` (the staged docs hub) | `docs.html` | `https://github.com/polvera-org/sandcrab/tree/main/docs` → `docs.html` |

- The brand link (`Sandcrab` logo + wordmark) is also **Home** and targets `./` with
  `aria-label="Sandcrab home"`. It no longer targets `landing/index.html`.
- The GitHub repository is a **separate** link, never merged with Docs: the header keeps the
  icon button (`aria-label="Sandcrab on GitHub (opens in a new tab)"`, `target="_blank"`,
  `rel="noopener"`) and the footer keeps a text **GitHub** link to
  `https://github.com/polvera-org/sandcrab`.
- The Quickstart pill targets `./#start` (the landing's `#start` station). `index.html#start`
  is an accepted equivalent; `landing/index.html#start` must no longer be the staged value.
- `aria-current="page"` mapping in `PAGES`:

  | Page | Current item |
  | --- | --- |
  | `docs/site/index.html` (staged `docs.html`) | **docs** (currently `None`) |
  | `walkthrough.html` | **walkthrough** |
  | `benchmarks.html`, `bench-report.html` | **bench** |
  | `presentation.html` | none (kept, linked from the hub, not in the nav) |

- Docs is now an internal link: drop `target="_blank"`, `rel="noopener"` and the sr-only
  “(opens in a new tab)” from that item. Keep them for the GitHub link.
- Footer note (default in `site-chrome.py`): `Sandcrab is an open-source Rust SDK for building
  agents and running their tools. Licensed Apache-2.0.` A page may override it through the
  `note="…"` marker, as `benchmarks.html` and `bench-report.html` do today.

### 2.2 Landing header and footer (`docs/site/landing-src/index.html`, D05)

The landing has its own copy of the chrome and must stay visually in step with §2.1.

- Brand: `#top` (back to top on the landing itself); no separate **Home** item.
- Keep the local section anchors in document order: `#workspaces`, `#backends`, `#tools`,
  `#protocol` (existing inbound fragments).
- Cross-page items use the **nested form**, because the landing source is built under
  `docs/site/landing/`:
  - **Walkthrough** → `../walkthrough.html`
  - **Benchmarks** → `../benchmarks.html`
  - **Docs** → `../docs.html`
  After promotion these become `walkthrough.html`, `benchmarks.html`, `docs.html` (§4.3 R4).
  The nested copy at `/landing/` keeps the `../` form and stays usable.
- GitHub: absolute repository URL, icon in the bar and a text link in the footer.
- Quickstart pill: `#start` (same page), unchanged.

### 2.3 Rules for every navigation link

- Internal staged links are relative and never begin with `/` (§4.4).
- External links open a new tab and say so (`target="_blank" rel="noopener"` plus an sr-only
  suffix); internal links do not.
- Labels are exactly `Home`, `Walkthrough`, `Benchmarks`, `Docs`, `GitHub` (title case, one
  word each). The hub’s `Docs` item is a self-link on `docs.html` and still carries
  `aria-current="page"`.

## 3. Primary actions

Exact labels, in this order: **Embed the agent**, **Try crab**, **Use the sandbox SDK**.
The first two are primary pills; the third stays visible beside them (quiet pill or text link),
never hidden behind a menu.

| Action | Guide | Source-relative from `docs/site/landing-src/index.html` | Source-relative from `docs/site/index.html` (hub) | Staged URL |
| --- | --- | --- | --- | --- |
| **Embed the agent** | `docs/embedding.md` | `../../embedding.md` | `../embedding.md` | `https://github.com/polvera-org/sandcrab/blob/main/docs/embedding.md` |
| **Try crab** | `docs/crab.md#zero-config-start` | `../../crab.md#zero-config-start` | `../crab.md#zero-config-start` | `https://github.com/polvera-org/sandcrab/blob/main/docs/crab.md#zero-config-start` |
| **Use the sandbox SDK** | `docs/execution.md` | `../../execution.md` | `../execution.md` | `https://github.com/polvera-org/sandcrab/blob/main/docs/execution.md` |

- The staged URLs are GitHub blob URLs because Pages serves only `docs/site`; the guides are Markdown in the repository. The build derives them from the source-relative forms (§4.3).
- Fragments and query strings survive the rewrite because the pattern captures `[^"]*`.
- Placements: hero (above the fold), the closing `#start` block, and the docs hub. The README (D01) uses ordinary repository-relative links and is not governed by this table.
- Hero helper text may name `crab` and `sandcrab-sdk`, but the action labels above do not change.

## 4. Routes

### 4.1 Staging pipeline as implemented (`scripts/build-pages.sh`)

1. `git ls-files docs/site` only: tracked files ship; untracked and ignored files never do.
2. Excluded: `docs/site/landing-src/`, `docs/site/presentation/extract-data.py`, every
   `docs/site/**/README.md`.
3. Files are copied to the output directory with their path below `docs/site/` preserved
   (default `_site`; the workflow passes `_site`, F01 passes a temp directory).
4. Every **top-level** `*.html` is rewritten in place (§4.3 R2). This runs before the moves below.
5. `index.html` (the hub) is renamed to `docs.html`.
6. `landing/index.html` is promoted to `index.html`, rewriting only `"../benchmarks.html"`.
7. Non-index files of `landing/` are copied to the root and `landing/assets/` over `assets/`.
8. `.nojekyll` is created.

Observed at this revision: 113 files staged.

### 4.2 Route inventory (verified by running the script)

| Source (tracked) | Staged path | URL at the origin root | Notes |
| --- | --- | --- | --- |
| `docs/site/landing/index.html` | `index.html` (promoted) | `/` | Canonical home; Vite output (E02 owns) |
| `docs/site/landing/index.html` | `landing/index.html` (kept) | `/landing/` | Nested copy, still usable; not the home target |
| `docs/site/index.html` | `docs.html` | `/docs.html` | Docs hub (D02 owns) |
| `docs/site/walkthrough.html` | `walkthrough.html` | `/walkthrough.html` | |
| `docs/site/presentation.html` | `presentation.html` | `/presentation.html` | Linked from the hub only |
| `docs/site/benchmarks.html` | `benchmarks.html` | `/benchmarks.html` | |
| `docs/site/bench-report.html` | `bench-report.html` | `/bench-report.html` | |
| `docs/site/3d/index.html` | `3d/index.html` | `/3d/index.html` | No shared chrome |
| `docs/site/3d/render.html` | `3d/render.html` | `/3d/render.html` | No shared chrome |
| `docs/site/assets/**` | `assets/**` | `/assets/**` | Static-page brand assets |
| `docs/site/landing/assets/**` | `assets/**` | `/assets/**` | Copied over the former; landing wins on a name clash |
| `docs/site/landing/*` (non-index) | `/*` | `/*` | Favicons, apple-touch-icon |
| `docs/site/landing-src/**` | excluded | not published | Sources only |
| `docs/site/presentation/extract-data.py` | excluded | not published | Generator input |
| `docs/site/**/README.md` | excluded | not published | |

`presentation/data.js` is copied as a normal asset (it is not excluded).

### 4.3 Rewrite rules

Let `B = https://github.com/polvera-org/sandcrab/blob/main`.

**R1 Mirroring.** Staged path = source path minus `docs/site/`, minus the exclusions above.

**R2 Top-level GitHub Markdown rewrite (current, keep).** For each top-level `*.html` at step 4:

- `"../../X"` → `"B/X"` (repository root)
- `"../X"` → `"B/docs/X"` (the `docs/` tree)

Only double-quoted attribute values are matched; `X` is `[^"]*`, so `?query` and `#fragment`
are preserved. External URLs, `#fragments` and bare siblings are untouched. The rule is textual,
not a link resolver: a top-level page that wrote `"../benchmarks.html"` would be sent to
GitHub. **No top-level page does that today** (verified), so authors must link staged siblings
bare (`benchmarks.html`, `walkthrough.html`, `docs.html`).

**R3 Hub rename.** `index.html` → `docs.html` after R2 (so the hub’s own `../*.md` links are
already GitHub URLs).

**R4 Landing promotion (extend).** Today only `"../benchmarks.html"` → `"benchmarks.html"`.
Frozen rules:

- In the **promoted** copy, `"../<page>.html[#frag]"` → `"<page>.html[#frag]"` for every
  `<page>.html` that exists as a staged top-level page: `benchmarks.html`, `docs.html`,
  `walkthrough.html`. (This is the “known local destinations” set; do not rewrite other
  `../` targets.)
- In **both** copies, `"../../X"` → `"B/docs/X"`, because the landing source and the built
  landing both sit one level below `docs/site/`: `../../X` resolves to `docs/X` in the
  repository (verified: `docs/site/landing-src/index.html + ../../embedding.md` =
  `docs/embedding.md`). This keeps the staged URLs frozen in §3. R2 maps `"../../X"` to
  `"B/X"` only because it runs on pages at `docs/site/`, where `../../` is the repository
  root. The nested copy lives at `/landing/`, so `../../` escapes the site root there too; it
  must become a GitHub URL, not a local path.
- The nested copy keeps its `../<page>.html` links unchanged: they resolve inside the staged
  site (`/landing/../benchmarks.html` = `/benchmarks.html`).

**R5 No rewrite in other subdirectories.** `3d/*.html` keep their own relative links; they are
not part of R2 and must not be swept into it.

**R6 GitHub base is `main`.** The script hardcodes `blob/main`, so repository links only resolve
after the guides are merged to `main`; they are not checked against a feature branch.

### 4.4 Repository subpath

The artifact is path-prefix agnostic and must be verified that way (F01 serves
`http://127.0.0.1:8000/sandcrab/`):

- All internal staged links and assets are relative; there is no root-absolute internal
  `/…` reference in any staged HTML (verified), and Vite uses `base: './'`.
- Therefore `/`, `/sandcrab/`, or any other prefix serves the same pages. The GitHub blob URLs
  are absolute and unaffected.
- The custom origin `https://sandcrab.polvera.org/` serves at the root; the subpath case is the
  project-Pages shape and the staging test.

### 4.5 Authoring rules

1. From a top-level page (`docs/site/*.html`): staged sibling = bare name; repository file =
   `../<path>` or `../../<path>` (rewritten by R2).
2. From `landing-src/index.html`: staged page = `../<page>.html`; repository file =
   `../../<path>` (rewritten by R4 in both copies).
3. Never write a root-absolute internal URL; never rely on a rewrite you did not freeze here.
4. Keep fragments case-sensitive and keep existing IDs (`#start`, `#workspaces`, `#backends`,
   `#tools`, `#protocol`, `#top`, `#main`).
5. Do not link `docs/plans/session-context-memory-spec.html` (untracked, excluded from the site).

### 4.6 Known current failure and required fixtures (C04)

- **Failure to capture:** promotion rewrites only the `"../benchmarks.html"` link, so any other
  `../` link added to the landing source breaks in the promoted copy, and any `../../` link
  breaks in both copies. The hub’s Home link also points at the nested landing.
- Fixtures: source hub, promoted landing, nested landing, a Markdown fragment, a local asset,
  and a repository subpath. Assert R1–R5, including that external links, query strings,
  fragments and nested asset URLs are preserved.
- A deliberately broken local URL must fail with its source path and the expected exit status
  documented for F01.

## 5. Stations

Source: `docs/site/landing-src/index.html` (`data-station`, `data-side`) and
`docs/site/landing-src/src/narrative.js` (`STATIONS`, `REST`, prop builders). `data-side` is the
side of the **illustration** (`.aside`); the text column is on the opposite side
(`style.css` grid rules). DOM order is the order below.

### 5.1 Frozen hooks

- Section IDs and `data-station` keys: `hero`, `turn`, `sdk`, `workspaces`, `backends`, `tools`,
  `protocol`, `crabagent`, `start`. `crabagent` is historical but frozen (key and fragment).
- Heading IDs: `hero-h`, `turn-h`, `sdk-h`, `ws-h`, `be-h`, `tools-h`, `protocol-h`, `ca-h`,
  `start-h`; nested `stats-h` inside `sdk`; page anchors `top`, `main`.
- `data-side` values stay as in the table; the text side must not swap.
- New hook for the short labels: `data-station-label="<label>"` on the same `<section>`. C05 may
  render it in a compact mobile index; D05 may use it as the poster caption on mobile. It must
  not replace the `h2`/`h1` text.

### 5.2 The nine-station table

Contrast values are WCAG 2.x ratios computed from the hex tokens at this revision (§5.4).

| # | Key | Text side (illustration side) | Expected illustration (target) | Short mobile label | Contrast note (light / dark) | Static fallback |
| --- | --- | --- | --- | --- | --- | --- |
| 1 | `hero` | left (right) | Sealed jar with lid on, crab pacing in front (`jar`, `disc`). Add the host application block (`host`, reused) outside the jar and one paper request card travelling to the crab, who turns to read it. | Overview | Glass rim 13.59 / 10.20; crab coral fill 2.34 / 6.25; ink outline 13.59 / **1.24** | `assets/crab/isolation.webp`; reduced-motion rest `h=0` |
| 2 | `turn` | right (left) | Jar opens, crab emerges, teal result cube glows, husk cracks, grains scatter (`jar`, `cube`, `husk`, `grains`). Keep one shell for the session and show model → tool → result with ordered event cards; the husk beat becomes a shell swap only when the sandbox changes, not every turn. | One turn | Husk 1.01 / 14.72; cube 4.13 / 3.54; ink-2 6.98 / 8.54 | `assets/crab/molting.webp`; rest `h=.72` |
| 3 | `sdk` | left (right) | Labelled blocks stack as the code reads, then spawn/bash vanish and the file card (`42`) remains (`block0..3`, `file`). Relabel to the agent example (AgentBuilder → start → ToolCallWaiting → issue_lookup); the execution-only variant is a text link, not a second scene. | Agent code | Block labels paper on teal700 9.28, on teal500 4.86; file card ink on paper 13.88 | `tide-clock` glyph poster; rest `h=1` |
| 4 | `workspaces` | right (left) | Burrow cutaway with crates, folder, sheets, pebbles; two ghost shells flash and fade (`burrow`, `ghost0`, `ghost1`). One teardown beat: the sandbox shell disappears, crates and a session-record card remain. | Workspace | Crates teal on deep sand; ghosts husk ≤ .8 opacity; rows ink-2 6.98 / 8.54 | `assets/crab/burrow.webp`; rest `h=.25` |
| 5 | `backends` | left (right) | Open jar with two grey crabs on the left, sealed sphere with an emissive teal kernel on the right; crab turns between them (`jar` lid off, `greys`, `sphere`). Keep the two archetypes; the text lists all four backends. | Backends | Sphere kernel emissive in both; grey shell `#93ADB1` mid-tone; shared-kernel warning in text (rust-text 5.54 / 7.27), never colour alone | `assets/crab/isolation.webp`; rest `h=.5` |
| 6 | `tools` | right (left) | Belt of mini tool cards plus one held card flipping through `TOOLS` (`belt`, `card`; six: bash, file_read, file_edit, grep, glob, list_dir). The held card alternates a guest `file_read` with a host `issue_lookup`, and one host card stays docked at the host tower, not on the belt. | Tools | Held card ink on paper 13.88; belt teal700 7.89 / **1.85** | `assets/crab/toolbelt.webp`; rest `h=.35` |
| 7 | `protocol` | left (right) | Host tower with flashing LED, cable drawing itself to the crab, request cards and a teal result cube travelling (`host`, `cable`, `packets`). Label three callers on the tower (ACP, Responses HTTP, sandbox server); one cable to `crabd`, identical frames. | Protocol | Cable ink 13.59 / **1.24**; packets paper vs teal cube; LED emissive | `assets/crab/one-wire.webp`; rest `h=.5` |
| 8 | `crabagent` | right (left) | Sandcastle assembles piece by piece, page on its front, flag on top (`castle_*`). Keep it as the page it built; foreground a prompt card, a resume loop and a tide-clock usage meter. The site origin stays a short credit in the text. | Try crab | Sand 10.22 on dark bg; page card ink on paper 13.88; meter uses text tokens | `assets/crab/window-door.webp`; rest `h=1` |
| 9 | `start` | left (right) | Open shore: water ring with foam, pebbles, the teal crate; crab waves (`water`, `pebbles`). Add four route markers / stepping stones for Embed, Host, CLI, Execute. | Start | Water 4.13 / 4.67; foam paper at .8; pills ink/bg 14.89 / 14.23 | `assets/crab/handoff.webp`; rest `h=1` |

Notes:

- The fallback images are the existing aside posters (decorative `alt=""`; each section already
  carries an sr-only scene description). They show when `html` lacks `.js` or has `.no-3d`
  (`style.css`), and move above the text at ≤ 860 px in those modes only.
- Reduced motion snaps to the `REST` frame above (a still), not to the poster; the poster is
  for no-JS / no-WebGL. Both must be kept.
- `tools` also carries the `tide-clock` and `few-grains` glyphs in the guard cards of the text
  column; those are text-column decoration, not the station fallback.
- At ≤ 860 px the aside is hidden while the film runs (the 3D moves to a bottom band), so the
  short label is the only station name visible on mobile besides the heading.

### 5.3 Measured contrast

Computed with WCAG 2.x relative luminance from `style.css`, `brand.css` and `kit3d/src/kit.js`
at this revision (not measured in a browser; `--img-filter` in dark is not modelled).

| Pair | Light | Dark |
| --- | --- | --- |
| Text `--ink` on `--bg` | 14.89:1 | 14.23:1 |
| Text `--ink-2` on `--bg` | 6.98:1 | 8.54:1 |
| Kicker `--ink-3` on `--bg` | **4.32:1** (below AA 4.5 for small text) | 5.88:1 |
| `--rust-text` link on `--bg` | 5.54:1 | 7.27:1 |
| Brand `--teal` on `--bg` | 4.76:1 | 7.98:1 |
| Crab coral `#FF6B4A` on sand / on bg | 2.34:1 (sand) | 6.25:1 (bg) |
| Ink outline `#0B2F38` on bg | 13.59:1 | **1.24:1** |
| Glass rim on bg | 13.59:1 (ink) | 10.20:1 (`#A9CBD2`) |
| Teal 500 `#1F7A8C` on sand / on bg | 4.13:1 (sand) | 3.54:1 (bg) |
| Teal 700 `#0F4C5C` on sand / on bg | 7.89:1 (sand) | 1.85:1 (bg) |
| Paper on teal 700 / teal 500 | 9.28:1 / 4.86:1 | same faces |
| Paper on ink (`#0B2F38`) | 13.88:1 | same faces |
| Husk `#E6ECEA` on sand / on bg | 1.01:1 (sand) | 14.72:1 (bg) |
| Dark sand `#CBC5B4` on dark bg | — | 10.22:1 |
| Water on bg / on sand | 4.13:1 (sand, `#1F7A8C`) | 4.67:1 (bg, `#2F8FA2`) |

Consequences for C05/D05: the fixed ink outline is not a silhouette carrier in dark; the coral
fill and the light glass rim must stay readable. The light-theme kicker at 4.32:1 is the one
text token below AA; if the style is touched, use `--ink-2` (6.98:1). The shared-kernel Docker
warning must remain text, never a colour-only cue.

## 6. Verification performed

All commands ran in the B05 worktree at `347169c`.

| Check | Command | Outcome |
| --- | --- | --- |
| Stage the site | `scripts/build-pages.sh $(mktemp -d)/sandcrab` | `staged 113 files`; root `index.html`, `docs.html`, `landing/index.html`, `walkthrough`, `presentation`, `benchmarks`, `bench-report`, `3d/*` all present |
| Markdown rewrite | grep the staged HTML | Hub: `../../README.md` → `…/blob/main/README.md`, `../protocol.md` → `…/blob/main/docs/protocol.md`; walkthrough: `../../crates/…` → `…/blob/main/crates/…` |
| Landing link depth | path normalisation of `docs/site/{landing-src,landing}/index.html` + `../../X` | both resolve to `docs/X`, so R4 targets `B/docs/X` (matching §3); `docs/site/index.html + ../X` also resolves to `docs/X` |
| Promotion rewrite | grep `"../"` in `index.html` vs `landing/index.html` | Promoted root: none (benchmarks became `benchmarks.html`); nested: `../benchmarks.html` kept |
| Root-absolute internal refs | grep `(href\|src)="/"` in staged HTML | none |
| Every local ref resolves | one-off Python resolver over staged HTML and CSS `url()` | all resolve |
| Repository subpath | `python3 -m http.server` over the staging parent, curl `/sandcrab/…` | 200 for `/sandcrab/`, `docs.html`, `landing/index.html`, `walkthrough`, `benchmarks`, `bench-report`, `presentation`, `3d/index.html`, a landing CSS asset |
| Top-level `"../*.html"` | grep `docs/site/*.html` | none (R2 is safe today) |
| `#zero-config-start` | grep `docs/crab.md` | `## Zero-config start` exists at line 85; referenced from lines 35 and 621 |
| Guide targets | file test | `docs/embedding.md`, `docs/execution.md`, `docs/sessions.md` **do not exist** at this revision (creators: C01, B03, B04) |

## 7. Unverified items and follow-up owners

| Item | Status | Owner |
| --- | --- | --- |
| `docs/embedding.md` and `docs/execution.md` as live link targets | Missing at this revision; the staged URLs will 404 on `main` until merged. Anchor `#zero-config-start` verified locally, not on GitHub. | C01, B03 (content); F01 (check after merge) |
| Public origin is the root, not a subpath | A01 confirmed `https://sandcrab.polvera.org/`; no `CNAME` in the artifact, so it depends on repository settings | H01 / maintainer |
| GitHub blob URLs resolve to `main` | The script hardcodes `blob/main`; the guides are branch-only | H01 (merge order) |
| Browser behaviour at 375 / 768 / 1440, keyboard, reduced motion, no-WebGL | Not run here (design handoff only) | G02 |
| Contrast of the actual rendered scenes | Ratios above are computed from tokens, not sampled from pixels | G02, C05 |
| The extended landing rewrite (R4) and the route checker | Not implemented yet; this document specifies them | C04 |

## 8. Integration

One commit on `task/B05`: this file only. Integrate it before C04, C05 and D05, which read it
as the shared contract. No deploy, push, tag or publish.
