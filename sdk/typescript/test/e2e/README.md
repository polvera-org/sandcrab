End-to-end tests against a real `sandcrab server` (`*.test.ts`, run with `pnpm test:e2e`), on Docker
or libkrun (`SANDCRAB_E2E_BACKEND`).
Unit tests against the in-process fake server live in `../unit`.

Each test file starts its own server as a child process (`--lifeline-stdin`, a private socket and
state directory under the system temp dir), drives it only through the public SDK, and stops it at
the end. The files run one at a time, so the printed timings are not skewed by each other.

Needs the pinned `ts-dev` template (`templates/build.sh ts-dev`), Docker (also for libkrun: the rootfs
is built from the template image) and:

| Variable | What |
| --- | --- |
| `SANDCRAB_BIN` | The `sandcrab` binary. Unset: every test is skipped |
| `SANDCRAB_E2E_BACKEND` | `docker` (default) or `libkrun` |
| `SANDCRAB_E2E_HOME` | libkrun only: a prepared `SANDCRAB_HOME` with the libraries and the helper (`sandcrab libkrun install --helper ...`); every libkrun server uses it as its state directory, so keep the path short (its run directory holds Unix sockets). The rootfs cache fills there (building it ahead saves the first test the wait: below). Unset on libkrun: every test is skipped |
| `SANDCRAB_CRABD` | The static `crabd` to inject (`scripts/build-crabd.sh`), passed to the server |
| `SANDCRAB_TEMPLATE_PINS` | The host's template pins; default `~/.sandcrab/template-pins` |
| `SANDCRAB_E2E_DATA` | Where the mount and self-test cases make their folders; default the current directory |
| `SANDCRAB_E2E_KEEP` | Keep each server's directory (state, `server.log`) after the run |

```sh
cargo build -p sandcrab-cli --bin sandcrab && scripts/build-crabd.sh
cd sdk/typescript
SANDCRAB_BIN=$PWD/../../target/debug/sandcrab \
SANDCRAB_CRABD=$PWD/../../target/$(uname -m | sed 's/arm64/aarch64/')-unknown-linux-musl/release/crabd \
pnpm test:e2e
```

On libkrun (Linux KVM or Apple Silicon):

```sh
export SANDCRAB_HOME=$HOME/.sce2e SANDCRAB_E2E_HOME=$HOME/.sce2e SANDCRAB_E2E_BACKEND=libkrun
cargo build --release -p sandcrab-backend-libkrun --bin sandcrab-krun
sandcrab --backend=libkrun libkrun install --helper target/release/sandcrab-krun
# Fill the rootfs cache ahead. Linux: `sandcrab rootfs build ts-dev base`. macOS has no
# `rootfs` command (Firecracker only); one run per template builds it:
sandcrab --backend=libkrun run -t ts-dev -- true
cd sdk/typescript && SANDCRAB_BIN=... SANDCRAB_CRABD=... pnpm test:e2e
```

Cases that cannot apply to a backend are skipped with the reason in the output.

## The vercel backend: `vercel.test.ts`

Synced mounts on a server with `backend = "vercel"`: copy in, `sync()`, conflicts, the copy back
at `destroy()`, a copy back that fails, a sandbox the provider ends. It has its own setup
(`vercel-harness.ts`), needs no Docker, no template image and no pin, and does not read
`SANDCRAB_E2E_BACKEND`: it runs whenever a provider is named, beside the files above
(`pnpm test:e2e`) or alone (`pnpm test:e2e:vercel`). Without a provider it is skipped.

**On the fake provider** (what CI runs; no credentials, loopback only):

| Variable | What |
| --- | --- |
| `SANDCRAB_BIN` | The `sandcrab` binary |
| `SANDCRAB_VERCEL_FAKE` | The `fake-vercel-provider` binary, an example of `sandcrab-backend-vercel` (test code, in no release) |
| `SANDCRAB_VERCEL_FAKE_CRABD` | A `crabd` built for this host (not the static one): it supervises the sandboxes' processes |
| `SANDCRAB_VERCEL_REQUIRED` | `1`: a suite that would skip fails instead (CI) |

```sh
cargo build -p sandcrab-cli --bin sandcrab && cargo build -p sandcrab-guest --bin crabd
cargo build -p sandcrab-backend-vercel --example fake-vercel-provider
cd sdk/typescript
SANDCRAB_BIN=$PWD/../../target/debug/sandcrab \
SANDCRAB_VERCEL_FAKE=$PWD/../../target/debug/examples/fake-vercel-provider \
SANDCRAB_VERCEL_FAKE_CRABD=$PWD/../../target/debug/crabd \
pnpm test:e2e:vercel
```

Every sandbox of the fake is a real `crabd` in the fake's process, with its own directory tree,
so a copy in and a copy back are real copies. Its programs run on this host as the test's user:
the cases reach a mount through `cwd` and relative paths only, and nothing is read-only there
(the real provider seals a `ro` mount). The server runs with `[vercel] reconnect_budget_secs = 1`,
a key that is refused against anything but a loopback `http://` provider, so a dead sandbox is
announced after about 2 s and not after a minute. Run on Linux so far (CI and `kvm-dedicated`).

**On the real provider** (on demand; it creates three sandboxes, one at a time, and costs money):
the variables of the Rust live e2e (`docs/ci.md`), and no `SANDCRAB_VERCEL_FAKE`.

```sh
scripts/build-crabd.sh x86_64 && cargo build -p sandcrab-cli --bin sandcrab
export SANDCRAB_VERCEL_E2E=1
export SANDCRAB_VERCEL_TOKEN=... SANDCRAB_VERCEL_TEAM_ID=team_... SANDCRAB_VERCEL_PROJECT_ID=prj_...
export SANDCRAB_VERCEL_CRABD="$PWD/target/x86_64-unknown-linux-musl/release/crabd"
export SANDCRAB_VERCEL_CRABD_SHA256="$(cut -d' ' -f1 "$SANDCRAB_VERCEL_CRABD.sha256")"
cd sdk/typescript && SANDCRAB_BIN=$PWD/../../target/debug/sandcrab pnpm test:e2e:vercel
```

Optional: `SANDCRAB_VERCEL_IMAGE` (another image by digest), `SANDCRAB_VERCEL_MAX_SESSION_SECS`
(default 2700). The token reaches the server through its environment and is written to no file.
The dead-sandbox case then waits for the real reconnect budget (up to three minutes). The
server's sandboxes are named `sc-e2e0…`, so the cleanup of the Rust live e2e
(`zz_cleanup_by_prefix`) removes what a killed run left; their TTL is 15 minutes in any case.
Also as an opt-in step of the manual workflow `e2e-vercel.yml` (input `typescript`).
