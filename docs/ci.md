# CI and releases

The GitHub Actions workflows live in [`.github/workflows/`](../.github/workflows/). All of
them run on GitHub-hosted runners only.

| Workflow | File | Runs on | What it does |
| --- | --- | --- | --- |
| CI | `ci.yml` | every PR, the merge queue, push to `release/**`, nightly 03:47 UTC, manual | fmt, clippy, unit tests, static `crabd` build |
| release | `release.yml` | `v*` tag push, manual | per-target tarballs and a **draft** GitHub release |
| E2E | `e2e.yml` | nightly 03:17 UTC, manual | Docker and Firecracker end-to-end suites |
| E2E Vercel (live) | `e2e-vercel.yml` | manual only, after an approval | The Vercel backend against real provider sandboxes |
| Pages | `pages.yml` | push to `main` touching the site, manual | stages `docs/site` and deploys it to GitHub Pages |

## CI (`ci.yml`)

Triggers: every pull request, the merge queue (`merge_group`), every push to a `release/**`
branch, a nightly run on `main` (03:47 UTC) and `workflow_dispatch`. A newer push to a PR cancels
the older run; pushes always finish.

**`main` is merge-queued** (ruleset `Merge queue on main`: merge commit, one group built at a
time, up to 5 PRs per group). A PR into `main` runs the fast checks only; the full matrix runs
on the merge group, the exact commit that lands on `main`, so there is no second run after the
merge. The nightly run keeps the Linux Rust cache on `main` warm, since merge-group caches are
not readable by later runs.

| Event | `check` OS | `crabd-musl` |
| --- | --- | --- |
| PR into `main` | `ubuntu-24.04` | skipped |
| merge group, PR into or push to `release/**`, manual | all three | both |
| nightly (`main`) | both Linux | both |

Jobs:

1. **`changes`** decides whether the Rust jobs run. A PR or merge group that touches only
   `docs/` or `*.md` files skips them (a merge group compares with its base commit). Pushes,
   the nightly run and manual runs always run them. If the diff cannot be computed,
   everything runs.
2. **`fmt`**: `cargo fmt --all -- --check` on `ubuntu-24.04`.
3. **`check`**: `cargo clippy --workspace --all-targets --locked -- -D warnings` and
   `cargo test --workspace --locked` on `ubuntu-24.04` (x86_64), `ubuntu-24.04-arm` (arm64) and
   `blacksmith-6vcpu-macos-15` (Apple Silicon, on Blacksmith), per the table above. macOS
   minutes are paid, so they run once per merge group, not on every PR push, and never nightly.
   Linux also installs `e2fsprogs` and `fakeroot`, so the rootfs and
   fake-VMM tests run instead of skipping, and `openssh-server` and `rsync` for the SSH test of
   `sandcrab server` (`SANDCRAB_SSH_REQUIRED=1` turns its skip into a failure). Only non-ignored tests run here.
4. **`crabd-musl`**: `scripts/build-crabd.sh` for x86_64 and aarch64 (not on PRs into `main`); the static `crabd` and its
   `.sha256` are uploaded as workflow artifacts (kept 3 days).
5. **`sdk-typescript`** (`ubuntu-24.04`, Node 26, pnpm store cached): `pnpm typecheck` and `pnpm test` in
   `sdk/typescript`, then `pnpm test:e2e:vercel`: the SDK's synced-mount cases
   (`test/e2e/vercel.test.ts`) through the real `sandcrab server` binary on the vercel backend.
   The provider is `fake-vercel-provider`, an example of `sandcrab-backend-vercel` (test code,
   loopback only, in no release), whose sandboxes are a real `crabd` each with its own
   directory tree. No secret, no Docker. `SANDCRAB_VERCEL_REQUIRED=1` turns a skipped suite
   into a failure. The SDK's Docker and libkrun e2e files need template images or a
   hypervisor and stay a local run (`sdk/typescript/test/e2e/README.md`).
6. **`changelog`** (`ubuntu-24.04`, Node 26, every run, docs-only PRs included): the script's
   tests, then `node scripts/changelog.mjs check`, against the PR's base on a pull request and
   on the entries only otherwise (merge group, push, nightly, manual).
7. **`ci-ok`** always reports. It fails if any job above failed or was cancelled; skipped jobs
   (docs-only PRs) count as success.

**Branch protection: require only `ci-ok`.** It reports on every PR, including docs-only ones,
so a required check never sits in "expected" forever. Do not add `paths-ignore` to the workflow
for the same reason.

**`docs/bench/results/` counts as code.** `sandcrab-bench` compiles files from there with
`include_str!`, so a PR that changes them runs the full matrix. If you add another
`include_str!` / `include_bytes!` path outside `crates/`, add it to the `changes` job too.

The Rust cache (`Swatinem/rust-cache`) is saved only from `main`; PRs restore it but never
write it.

**Changelog entries.** A PR's changelog line is a file in [`changes/`](../changes/README.md),
never a line in `CHANGELOG.md`. `node scripts/changelog.mjs check` checks every entry and
refuses a PR that adds lines to `CHANGELOG.md` outside a release (a new `## [<version>] - <date>`
heading). CI runs it in the `changelog` job (job 6 above); run it before you push too.

## Releases (`release.yml`)

**Tag push (`v*`).** Each target is built natively on its own runner:

| Target | Runner | Contents |
| --- | --- | --- |
| `aarch64-apple-darwin` | `blacksmith-6vcpu-macos-15` | `sandcrab`, `crab`, `sandcrab-krun` (ad-hoc signed), `crabd` (aarch64 musl) |
| `x86_64-unknown-linux-gnu` | `ubuntu-24.04` | `sandcrab`, `crab`, `sandcrab-krun`, `crabd` (x86_64 musl) |
| `aarch64-unknown-linux-gnu` | `ubuntu-24.04-arm` | `sandcrab`, `crab`, `sandcrab-krun`, `crabd` (aarch64 musl) |

Each archive is `sandcrab-<version>-<target>.tar.gz` with a `.sha256` next to it. It also holds
a `sandcrab-agent` link to `crab` (the agent's name in 0.4.x, kept during 0.5.x),
`crabd.sha256`, `LICENSE`, `README.md`, a generated `INSTALL.md`, `templates/`,
`scripts/fetch-libkrun.sh` and, on Linux, `scripts/fc-net-setup.sh`.

The two Linux jobs also build a standalone static `crab` with
`scripts/package-crab-musl.sh` (`--no-default-features --features host-sandbox`, musl,
`+crt-static`), natively on the same runner (no cross toolchain). `scripts/package-sandcrab-agent-musl.sh`, its
name in 0.4.x, forwards to it. It writes two archives of the same binary for `x86_64` and `aarch64`, each with a
`.sha256` next to it: `crab-<version>-<arch>-unknown-linux-musl.tar.gz` (holding `crab`, a `sandcrab-agent`
link and `LICENSE`) and, during 0.5.x, `sandcrab-agent-<version>-<arch>-unknown-linux-musl.tar.gz` (holding
`sandcrab-agent` and `LICENSE`), for hosts that pin the old name. No `crabagent-*` archive is built any more.
It is for hosts that run `crab acp --host-sandbox` and have an older glibc than the
`*-linux-gnu` archives need (2.39), such as a `debian:bookworm-slim` container (2.36). The
script refuses a binary that `file -L` does not call static or whose `--version` is wrong under
either name, and prints the binary's own SHA-256 next to each archive's.

The `publish` job then checks every `.sha256`, requires both musl archives (`crab-*` and `sandcrab-agent-*`), writes
a combined `SHA256SUMS` and creates a **draft** release with generated notes. The tag must
match the workspace version (`v0.2.0` ↔ `0.2.0`), or the build fails.

To cut a release:

1. On a `release/0.2.0` branch: bump the workspace version in `Cargo.toml`, then write the
   changelog from the entries in `changes/` (one file per pull request, see
   [changes/README.md](../changes/README.md)): `node scripts/changelog.mjs preview` shows the
   notes, and `node scripts/changelog.mjs release 0.2.0 --date <day>` writes
   `## [0.2.0] - <day>` into `CHANGELOG.md` grouped by section, deletes the entries and prints
   the notes (paste them into the GitHub release, or use them as its body). An opening paragraph
   or upgrade notes are still written by hand under the new heading. Commit, push the branch,
   and wait for CI to pass there, macOS included. A release candidate leaves the entries in
   place.
2. Move `main` to that exact commit (fast-forward only), then tag it:

   ```bash
   git fetch origin
   sha=$(git rev-parse origin/release/0.2.0)
   # Must print exactly "success": every push run of CI on this commit passed.
   gh run list --workflow ci.yml --commit "$sha" --event push \
     --json conclusion --jq '[.[].conclusion] | unique | join(",")'
   git push origin "$sha:refs/heads/main"   # never --force
   git tag v0.2.0 "$sha" && git push origin v0.2.0
   ```

   `main` is merge-queued, so this push uses the admin bypass of its rulesets (organization and
   repository admins only). That is on purpose: the tag lands on the exact commit the release
   branch tested on all three systems, and a queued PR would add a merge commit and run the full
   matrix, macOS included, a second time. There is no CI run on `main` for this push, so the two
   guards above are the check: every `push` run of CI on that SHA green, and a plain push, which
   git refuses when it is not a fast-forward. The check reads `push` runs only, because a pull
   request from the release branch would add a Linux-only run on the same commit, and a green one
   must not hide a red full run. Anything other than exactly `success` (empty, `failure`, a run
   still going) means stop. The bypass also lifts the ruleset's force-push block, so never add
   `--force`. If the push is refused because `main` moved, merge `main` into the release branch,
   push it, wait for CI there again, and start this step over.
3. Wait for the release workflow, then open the draft on GitHub, check the assets and notes, and
   publish it by hand.

Details:

- A tag with a `-` in it (`v0.3.0-rc.1`) makes a **prerelease**.
- Re-running the workflow updates a draft's assets. It refuses to touch a release that is
  already published.
- **`workflow_dispatch`** builds the archives and uploads them as workflow artifacts (kept 14
  days). It never creates a release.
- **No Rust cache in release builds.** A tag run can restore caches saved by `main`, which would
  let a poisoned cache reach shipped binaries. Release binaries are always built clean.

**Build an archive locally** (native only: the host triple must match the target):

```sh
scripts/package-release.sh aarch64-apple-darwin --dry-run   # print the plan, build nothing
scripts/package-release.sh aarch64-apple-darwin             # -> target/dist/
scripts/package-release.sh x86_64-unknown-linux-gnu --out dist --expect-version 0.2.0
```

It needs the rustup targets `<target>` and `<arch>-unknown-linux-musl`, and `musl-tools` on
Linux. `CARGO_TARGET_DIR` and `SANDCRAB_SIGN_IDENTITY` are honoured.

The static `crab` archive (Linux only, native arch, default: the host's; needs the rustup
target `<arch>-unknown-linux-musl` and `musl-tools`, whose `musl-gcc` builds `ring`'s C):

```sh
scripts/package-crab-musl.sh --dry-run
scripts/package-crab-musl.sh x86_64 --out dist --expect-version 0.2.0
```

## End-to-end tests (`e2e.yml`)

Triggers: nightly at 03:17 UTC, and `workflow_dispatch` with a `backend` input (`all`, `docker`,
`firecracker`). The schedule runs every suite. The workflow has no secrets; the agent test uses
a scripted fake LLM.

- **Docker e2e** (`ubuntu-24.04`): builds a static `crabd` and the `base`, `python-dev`,
  `ts-dev` and `general` templates, then runs the `#[ignore]`d suites of `sandcrab-backend-docker`,
  `sandcrab-sdk`, `sandcrab-cli`, `sandcrab-rootfs` and `sandcrab-agent`. The SSH test of
  `sandcrab-cli` (`server_ssh`) runs as root: the runner's uid is 1001 and the sandbox's is 1000.
- **Firecracker e2e** (`ubuntu-24.04`, x86_64 only): enables `/dev/kvm`, fetches the pinned
  kernel and `firecracker`, sets up the tap pool with `scripts/fc-net-setup.sh`, then runs
  `firecracker_kvm`, the SDK suite with `SANDCRAB_E2E_BACKEND=firecracker`, and the `crabd`
  vsock loopback test (skipped with a notice if `vsock_loopback` cannot be loaded).

KVM on standard hosted Linux runners works today but is not documented by GitHub. If it goes
away, the first step fails fast with a "No KVM" error instead of failing deep inside a test.

Each suite runs even if an earlier one failed, as long as its prerequisites built.

**libkrun e2e is a local run.** Hosted macOS runners have no nested virtualization, so there are
no Hypervisor.framework guests in CI. Run it on an Apple Silicon Mac set up as in
[hosting.md §2](hosting.md#2-macos-apple-silicon):

```sh
cargo build --release -p sandcrab-backend-libkrun --bin sandcrab-krun
sandcrab libkrun install --helper target/release/sandcrab-krun
sandcrab template pin base ts-dev
scripts/build-crabd.sh
export PATH="$(brew --prefix e2fsprogs)/sbin:$PATH"
cargo test -p sandcrab-backend-libkrun --test libkrun_vm -- --ignored --test-threads=1
SANDCRAB_E2E_BACKEND=libkrun cargo test -p sandcrab-sdk --features libkrun -- --ignored --test-threads=2
cargo test -p sandcrab-agent --test libkrun_e2e -- --ignored
```

On a Linux KVM host, see [hosting.md §3.4](hosting.md#34-libkrun-on-linux).

GitHub disables scheduled workflows after 60 days without repository activity. If the nightly
run stops, re-enable it from the Actions tab.

## Live Vercel e2e (`e2e-vercel.yml`)

The only workflow that holds secrets and the only one that spends money: it creates real
sandboxes at the provider. So it never runs on a push, a pull request or a schedule.

- **Trigger**: `workflow_dispatch` only. Inputs: `crabd_delivery` (`upload`, the default, or
  `image`), `image` (another image by digest; empty means the managed image pinned in the
  test; required in image mode: the reference `templates/push-vercel.sh base` printed, pushed
  with a `crabd` from the same commit), `max_session_secs` (the plan's session limit,
  default 2700 for Hobby) and `typescript` (off by default: also run the TypeScript SDK's
  `test/e2e/vercel.test.ts` through `sandcrab server` against the provider; three more
  sandboxes, one at a time. **Not run yet** as of 2026-12-03: CI runs the same file on the
  fake provider only).
- **Approval**: the job runs in the GitHub environment `vercel-e2e`. A run waits there until a
  reviewer approves it, and sees no secret before that.
- **One run at a time** (a fixed concurrency group): two runs against one project would remove
  each other's sandboxes in the cleanup.
- **No Rust cache**, for the reason given under releases: a restored cache would run in a job
  that holds secrets.

One-time setup, in the repository settings:

1. Create the environment `vercel-e2e` and add **required reviewers**. Without them the
   approval gate does not exist.
2. Add three **environment** secrets (not repository secrets): `VERCEL_TOKEN`, `VERCEL_TEAM_ID`
   and `VERCEL_PROJECT_ID`. Use a project that holds nothing else.

The secrets are passed to the steps that talk to the provider (the live e2e, the cleanup and,
with `typescript`, the SDK's e2e) and to no other step.

What a run does:

1. Builds the static `crabd` (`scripts/build-crabd.sh x86_64`) and the test binary.
2. Runs `sandcrab-backend-vercel --test vercel_e2e` with `--test-threads=1`. By default `crabd`
   goes in by upload onto the provider's managed image, pinned by digest; with
   `crabd_delivery: image` the sandboxes boot the given template image, which carries it.
3. Runs `zz_cleanup_by_prefix` whatever happened before: it stops and deletes every sandbox
   named `sc-e2e0…` and fails if one is still listed.

| Test | Sandbox | Checks |
| --- | --- | --- |
| `doctor_token_and_project` | none | The list call `sandcrab doctor` makes; the `crabd` pin |
| `core_tools_process_ttl` | no mounts, network `disabled` | Spawn time, the image digest the provider reports, native tools, a `bash` timeout, a process, no DNS and no connection, link-local, warm call latency, TTL extension, destroy |
| `mounts_sync_and_seal` | three synced mounts, network `unrestricted` | Sync in (modes, symlinks, owner), the sealed read-only mount (`EROFS` for the sandbox user, no `sudo`, no remount), a hostile tree from the guest, sync out on demand and at destroy, a conflict on an ad-hoc mount, HTTPS and HTTP out, link-local |
| `egress_reconnect_reap` | no mounts, network `egress_restricted` | The domain allowlist, link-local, reconnect after `crabd` was silent for 12 s, reap by name prefix, the backend exit that follows |

Cost of one run: 3 sandboxes of 1 vCPU, one at a time, each with a session of at most 7 minutes
that the test ends after 15 to 35 seconds; about 1 sandbox-minute and 40 control-plane calls in
all. Each test also removes what it created under its own name prefix, pass or fail.

The run prints its numbers as `E2E-METRIC name=value` lines. Read the spawn times with the
upload in mind: in upload mode every spawn sends a 3.4 MB archive to the provider first.

**Run it by hand** with the same variables (the test file's header lists them all):

```sh
scripts/build-crabd.sh x86_64
export SANDCRAB_VERCEL_E2E=1
export SANDCRAB_VERCEL_TOKEN=... SANDCRAB_VERCEL_TEAM_ID=team_... SANDCRAB_VERCEL_PROJECT_ID=prj_...
export SANDCRAB_VERCEL_CRABD="$PWD/target/x86_64-unknown-linux-musl/release/crabd"
cargo test -p sandcrab-backend-vercel --test vercel_e2e -- --ignored --test-threads=1 --nocapture
```

Without `SANDCRAB_VERCEL_E2E=1` every test in the file returns at once, also under `--ignored`.

First live runs, 2026-12-03 (Hobby plan, region `iad1`, test host `kvm-dedicated`): green twice
in a row, nothing left at the provider. A third run, on the integrated branch after the review
fixes, was green with the same numbers:
[reviews/vercel-backend-results.md](reviews/vercel-backend-results.md#live-run).

| Measured | Value | Note |
| --- | --- | --- |
| Warm tool call, p50 | 19 to 22 ms (`bash true`), 18 to 21 ms (`file_read`) | 50 calls each, three runs; p95 22 to 50 ms, and 119 ms once for `file_read`. The target is under 30 ms |
| Spawn without mounts | 5.8 to 8.2 s | Seven spawns. Upload mode, and the control-plane calls of these runs went through a relay on a second host, which the 3.4 MB upload paid for most (3.9 to 6.3 s) |
| The same, provider calls only | about 2.8 s | Medians as the relay saw them: create 0.64 s, file write 1.44 s, `crabd prepare` 0.30 s; then connect, `auth` and `hello` 0.3 to 0.5 s |
| Spawn with three mounts | 6.7 to 7.1 s | Same caveat; sync in and the seal are under 1 s of it |
| Sync out, two small mounts | 0.2 to 0.4 s | |
| Destroy | 2.0 to 2.3 s | Stop is synchronous at the provider (1.3 s) |
| Silent connection noticed | 6.0 s | With the test's 2 s ping and 6 s idle limit; 45 s with the defaults |

The design's target of a spawn under 2 s is **not met in upload mode**.

**Image mode**, 2026-12-03 (flow step `template-image`): the `base` template image pushed by
`templates/push-vercel.sh`, same plan, region and test host, the control-plane calls again
through a relay (the token stays on another host). One full run green, then
`core_tools_process_ttl` once more, green; nothing left at the provider. Run by hand as above,
plus:

```sh
export SANDCRAB_VERCEL_CRABD_DELIVERY=image SANDCRAB_VERCEL_IMAGE='sandcrab-base@sha256:<digest>'
```

| Measured | Value | Note |
| --- | --- | --- |
| Spawn without mounts | 2.6 to 3.8 s | Three spawns (two `disabled`, one `egress_restricted`); 3.8 s is the one with a 2.0 s create |
| The same, provider calls only | about 1.5 s | Create 0.9 s (2.0 s once), bootstrap files (under 1 KB) 0.3 s, `crabd prepare` 0.3 s, as the relay saw them; then connect, `auth` and `hello` 0.4 to 0.6 s, direct |
| Spawn with three mounts | 3.5 s | |
| Warm tool call, p50 | 19.2 to 19.5 ms (`bash true`), 18.1 ms (`file_read`) | p95 21 to 24 ms |
| Destroy | 2.0 s | |

So the relay costs about 0.7 s of each spawn here: without it the same spawns would take about
1.9 s (3.1 s with the slow create). That run was not made, so the 2 s target is **still not
shown**, and a create of 2 s, seen twice in six, would miss it on its own.

## Pages (`pages.yml`)

Publishes the static site in `docs/site` to GitHub Pages. It runs on a push to `main` that
touches `docs/site/**`, `scripts/build-pages.sh` or the workflow itself, and on manual runs.
That is the only deployment trigger: a feature branch never publishes the site, so a change
is visible only after it is merged to `main`.

`scripts/build-pages.sh <dir>` stages the artifact:

- It reads `git ls-files docs/site`, so only tracked files ship; untracked and ignored files
  never do. It also deletes the output directory first (`rm -rf "$out"`), so a stale file from
  an earlier run cannot survive.
- `docs/site/landing/index.html` is promoted to the root `index.html`; the original stays as
  the nested `/landing/` copy. The docs hub `docs/site/index.html` becomes `docs.html`.
- Links into the repository become `https://github.com/polvera-org/sandcrab/blob/main/...`
  URLs. They target **main**, so they only resolve after the linked file is merged there;
  they are not checked against a feature branch.

Check the staged artifact with:

```sh
python3 scripts/check-pages.py --base-path /sandcrab/
```

It stages the site, then checks the expected routes, every local link, fragment and asset,
that no internal reference is root-absolute, and that GitHub links resolve in the local tree
(Markdown fragments included). `--base-path /sandcrab/` mirrors the project-Pages subpath
(`http://127.0.0.1:8000/sandcrab/`); the default is `/`. `--site <dir>` checks an existing
staging instead of creating one, and `--fixtures` runs only the staging fixtures in
`scripts/fixtures/pages/`, independent of the site pages. The exit status is 0 when
everything resolves and 1 otherwise, naming the source path of each problem.

For F01, against the preview it serves:

```sh
python3 scripts/check-pages.py --site "$preview/sandcrab" --base-path /sandcrab/
```

Expected exit status: **0**.

## Runners and cost

Linux jobs run on GitHub-hosted standard runners (`ubuntu-24.04`, `ubuntu-24.04-arm`), free for
public repositories. macOS jobs run on Blacksmith (`blacksmith-6vcpu-macos-15`, paid per minute):
GitHub often had no macOS runner free, which cancelled the job and turned the run red, and the
macOS release build was slow. The macOS 15 image is used; binaries built on 15 run on 26.

There are no self-hosted runners, on purpose: a pull request from a fork would run its code on
our machines.

If CI speed ever matters, these are drop-in paid options (change `runs-on`):

- **Blacksmith**: 3,000 free minutes a month, KVM on x86_64.
- **WarpBuild**: KVM through a runner label.
- **Ubicloud**: the cheapest Linux runners.

BuildJet shut down in March 2026.

## Platform notes

- **Linux.** Release binaries are built on Ubuntu 24.04 and need glibc 2.39 or newer (Ubuntu
  24.04+, Debian 13+). `crabd` is static and runs in any Linux guest.
- **macOS.** Binaries are ad-hoc signed, not notarized. If you downloaded the archive with a
  browser, clear the quarantine flag in the extracted directory:
  `xattr -dr com.apple.quarantine .`. Developer ID signing and notarization are planned for the
  official launch (review item R10; see [hosting.md §5](hosting.md#5-release-signing-macos)).
- **Windows.** Not supported natively. Use WSL2 with Ubuntu and the Linux x86_64 archive. Use the
  Docker backend, with Docker Desktop's WSL integration or Docker Engine installed inside WSL.
