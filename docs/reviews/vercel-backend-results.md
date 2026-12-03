# Vercel backend: verification of the integrated branch

The flow `vercel-backend` was built in about twenty steps, each verified on its own branch. This
page records the first run of **everything together**: the tree of `feat/vercel-backend` at
`b96a461` plus the fixes listed below (`feat/vb-final`), on 2026-12-03. It also holds the list of
what was not verified, for the whole branch.

Hosts: `kvm-dedicated` (bare-metal x86_64, Linux 7.0, Docker 29.10, KVM, rustc 1.100.0, Node
26.13) for every Rust and e2e suite; `mac-m2` for a second run of the TypeScript unit tests,
typecheck and build. The provider: Vercel Sandbox, Hobby plan, region `iad1`.

The suites ran in a private state directory (`SANDCRAB_HOME`), with a `crabd` built from this
tree (protocol 0.4), the template images already on the host (they carry no `crabd`, so they
needed no rebuild; pinned again in the private state directory with `sandcrab template pin`),
and under the host's e2e lock.

The planned soak did **not** run and has no section here: see [Not verified](#not-verified).

## Suites

"Ignored" suites are the `#[ignore]`d ones that need Docker, KVM or the provider. None of them
had run on this branch before.

### Rust

| Suite | Command | Result |
| --- | --- | --- |
| Format | `cargo fmt --all -- --check` | clean |
| Lints | `cargo clippy --workspace --all-targets -- -D warnings` | no warnings |
| Unit and fake-provider tests | `cargo test --workspace` | **1289 passed**, 0 failed (93 ignored), 83 test binaries and doc-test sets |
| Static `crabd` | `scripts/build-crabd.sh x86_64` | built, 6 621 320 bytes |
| Docker backend e2e | `cargo test -p sandcrab-backend-docker --test docker_e2e -- --ignored` | 15 passed |
| Rust SDK e2e on Docker | `SANDCRAB_E2E_BACKEND=docker cargo test -p sandcrab-sdk -- --ignored --test-threads=2` | 20 passed |
| CLI on Docker, and `sandcrab server` on Docker (`cli`, `e2e_server`, `e2e_server_ops`, `e2e_server_streams`) | `cargo test -p sandcrab-cli -- --ignored --test-threads=1` | 11 passed |
| Rootfs pipeline | `cargo test -p sandcrab-rootfs --test rootfs_docker -- --ignored` | 2 passed |
| crabagent on Docker (scripted LLM) | `cargo test -p sandcrab-agent --test docker_e2e -- --ignored` | 2 passed |
| `crabd` forward in a `--network none` container | `cargo test -p sandcrab-guest --test forward -- --ignored` | 1 passed |
| The seal of a read-only mount, as root (review M2) | `sudo <test binary of sandcrab-guest tests/sync.rs> --ignored sync_seal_root` | 1 passed |
| Firecracker artifacts | `cargo test -p sandcrab-backend-firecracker --lib -- --ignored --exact artifacts::tests::fetch_real_artifacts` | 1 passed |
| Firecracker on KVM | `cargo test -p sandcrab-backend-firecracker --test firecracker_kvm -- --ignored --test-threads=1` | 6 passed (among them the workspace copy and sync back, whose staging and commit code moved to core in this flow) |
| Rust SDK e2e on Firecracker | `SANDCRAB_E2E_BACKEND=firecracker cargo test -p sandcrab-sdk --features firecracker -- --ignored --test-threads=2` | 20 passed |
| libkrun on KVM | `cargo test -p sandcrab-backend-libkrun --test libkrun_vm -- --ignored --test-threads=1` | 23 passed. With the libkrun build that was on the host: 20 passed, 3 failed (see below) |
| Rust SDK e2e on libkrun | `SANDCRAB_E2E_BACKEND=libkrun cargo test --no-fail-fast -p sandcrab-sdk --features libkrun -- --ignored --test-threads=2` | 20 passed, after the fix below. Before it, one run of three had `process_handle_bytes_in_bytes_out_cancel_exit` fail (19 passed, 1 failed) |
| crabagent on libkrun (scripted LLM) | `cargo test -p sandcrab-agent --test libkrun_e2e -- --ignored` | 1 passed |
| Live e2e against the provider | `SANDCRAB_VERCEL_E2E=1 cargo test -p sandcrab-backend-vercel --test vercel_e2e -- --ignored --test-threads=1 --nocapture` | 5 passed, once ([below](#live-run)) |

Could not run:

| Suite | Why |
| --- | --- |
| `crabd` over vsock loopback (`sandcrab-guest`: `vsock::tests::serve_over_vsock_loopback`, `process_open` `vsock_connections_hand_over_too`) | Needs the kernel module `vsock_loopback`, which is not loaded on `kvm-dedicated`; a shared host's modules were left alone. The nightly Firecracker job loads it on a hosted runner |
| Anything on macOS: libkrun on Hypervisor.framework, Docker Desktop over the `tcp` transport, the Rust unit tests on a case-insensitive filesystem | No Rust build was made on `mac-m2` for this run |
| arm64 | No arm64 host in this run. `crabd` for `aarch64` was not built here either (CI builds it) |

About the libkrun runs. The libkrun that was installed on `kvm-dedicated` had been built without
its `net` feature, so the cases that need the userspace netstack failed with it (three in
`libkrun_vm`, one in the SDK suite), as recorded for the server and SDK milestone. For this run
libkrun 1.19.8 was built again from the pinned source (`sandcrab libkrun install --force
--from-source`, in the private state directory, 71 s); the numbers above are with that build,
which closes the open item "the libkrun netstack e2e on a host whose libkrun has the `net`
feature" for this host. The host's own installation was not changed. The private state directory also had to be short: with a
long path `doctor` refuses the configuration, because the run directory would not fit a Unix
socket path (limit 103 bytes).

### TypeScript

Run in `sdk/typescript`, on `kvm-dedicated` with Node 26.13 unless said otherwise.

| Suite | Command | Result |
| --- | --- | --- |
| Unit tests (fake server, API 1.1 and 1.0) | `pnpm test` | 78 passed, 0 failed. Also on `mac-m2`, with Node 22: 78 passed |
| Types | `pnpm typecheck` | clean (both hosts) |
| Build | `pnpm build` | clean (both hosts) |
| Synced mounts through a real `sandcrab server` on the vercel backend, **stand-in provider** | `SANDCRAB_BIN=... SANDCRAB_VERCEL_FAKE=... SANDCRAB_VERCEL_FAKE_CRABD=... SANDCRAB_VERCEL_REQUIRED=1 pnpm test:e2e:vercel` | 4 passed, 0 failed |
| A real server on Docker | `SANDCRAB_BIN=... SANDCRAB_CRABD=... pnpm test:e2e` | 54 tests: 52 passed, 2 skipped, 0 failed. The vercel file is skipped as a whole here (no provider named) and is not among the 54 |
| A real server on libkrun | `SANDCRAB_E2E_BACKEND=libkrun SANDCRAB_E2E_HOME=... SANDCRAB_BIN=... SANDCRAB_CRABD=... pnpm test:e2e` | 54 tests: 52 passed, 2 skipped, 0 failed, after the fix below. Before it: 51 passed, 1 failed |

Skipped in both server runs, as before: the cross-uid case (it needs a second local user) and
the mount-cap case of the other backend.

Not run: `test/e2e/vercel.test.ts` against the real provider.

## Fixes made in this run

| Commit subject | What was wrong |
| --- | --- |
| `test(sdk-ts): find libkrun helpers by argv on Linux` | The lifetime e2e counted `sandcrab-krun` helpers with `pgrep -x`. On Linux libkrun renames the process (`comm` is `libkrun VM`), so it found none and the server-restart case failed on libkrun (51 passed, 1 failed). The change that introduced `pgrep` was made for macOS, which has no `/proc`, and is older than this flow; Linux now reads `/proc` again, macOS keeps `pgrep` |

| `test(sdk): wait for a process tree before counting it` | `e2e_process` counted the children of `sh -c "sleep & sleep"` right after `started()`, which says the shell was exec'd, not that it has forked. On libkrun, where a call takes a millisecond, the count once came too early. The case now waits for the tree (up to 10 s). Passed 5 of 5 on libkrun afterwards, and on Docker and Firecracker. Older than this flow too |

No product code needed a fix: both changes are in tests, and neither test was touched by this
flow. fmt, clippy, the unit tests and every other ignored suite that could run passed on the
integrated tree as merged. After the two fixes, fmt, clippy and `cargo test --workspace` were
run once more: clean, clean, 1289 passed and 0 failed; the TypeScript unit tests and typecheck too (78 passed).

## Live run

One run of the live e2e, then the two commands of the operator guide, on 2026-12-03 from
`kvm-dedicated`. `crabd` in upload mode on the provider's managed image, 1 vCPU, Hobby plan.
As in the earlier live step, the control-plane calls went through a relay on a second host
that held the credentials; the test host had only a throwaway token and placeholder ids. The
WebSocket to each sandbox went direct.

Why once more: the review fixes changed `crabd prepare`, `crabd seal` and the archive reader
after the last live run.

| Test | Result |
| --- | --- |
| `doctor_token_and_project` | ok |
| `core_tools_process_ttl` | ok |
| `mounts_sync_and_seal` | ok |
| `egress_reconnect_reap` | ok |
| `zz_cleanup_by_prefix` | ok, nothing to remove |

| Measured | This run | The two runs of the earlier step |
| --- | --- | --- |
| Spawn without mounts | 7.7 s, and 7.5 s with `egress_restricted` | 5.8 to 8.2 s |
| of it: create / upload / `crabd prepare` / connect, `auth`, `hello` / first call | 1.1 / 5.5 / 0.44 / 0.48 / 0.15 s | upload 3.9 to 6.3 s |
| The same three calls as the relay saw them (provider time only) | create 0.54 to 0.75 s, file write 1.3 to 2.3 s, `crabd prepare` 0.28 to 0.30 s (four spawns) | 0.64 / 1.44 / 0.30 s (medians) |
| Spawn with three synced mounts, the seal included | 7.3 s | 6.7 to 7.1 s |
| Warm tool call, p50 (50 calls) | 18.0 ms (`bash true`), 17.2 ms (`file_read`); p95 22.3 and 23.3 ms | 19 to 22 ms, 18 to 21 ms |
| Sync out, two small mounts | 0.25 s | 0.2 to 0.4 s |
| Destroy | 2.0 s | 2.0 to 2.3 s |
| A silent `crabd` noticed, and the connection back | 6.0 s, 12.1 s (test timing: 2 s ping, 6 s idle limit; `crabd` silenced for 12 s) | 6.0 s |

The spawn target of the design (under 2 s) is not met in upload mode. The warm call target
(p50 under 30 ms) is.

The guide's commands, with a config in upload mode:

```text
$ sandcrab doctor --backend vercel --vercel-config vercel.toml
[ ok ] vercel:config        vercel.toml parses
[ ok ] vercel:crabd         upload mode: <path>/crabd matches crabd_sha256 (uploaded into every sandbox; it must be a static linux/amd64 build)
[ ok ] vercel:token         SANDCRAB_VERCEL_TOKEN: accepted by the provider
[ ok ] vercel:project       team `<team id>`, project `<project id>`: the provider listed its sandboxes
[ ok ] vercel:image:base    vercel/sandbox/universal@sha256:<digest> (pinned by digest; whether the provider has it is first seen at a spawn, doctor creates no sandbox)
[warn] vercel:image:ts-dev  template `ts-dev` has no image in [vercel.images]: spawns from it are refused
[info] vercel:session       max_session_secs = 2700: a sandbox needs a TTL, of at most 2580 s; region iad1
[ ok ] vercel               vercel: ready (one provider microVM per sandbox; mounts are synced, not live)

$ sandcrab --backend vercel --vercel-config vercel.toml run -t base --vcpu 1 --memory-mb 2048 --ttl 300 -- 'uname -a'
Linux <host> 6.18.56 #1 SMP ... x86_64 GNU/Linux          (exit 0, 8.4 s wall clock, destroy included)

$ sandcrab --backend vercel --vercel-config vercel.toml run -t base --ttl 300 -- 'true'
error: spawning a `base` sandbox: policy cannot be enforced: memory_mb = 512 with vcpu = 1: memory is fixed at 2048 MiB per vCPU on the vercel backend; ask for memory_mb = 2048          (exit 1, nothing created)
```

(`doctor` printed the same warning for `python-dev` and `render`; ids and the host name are
replaced here.)

Spent: 4 sandbox starts (three by the e2e, one by `sandcrab run`), never more than one alive,
65 sandbox-seconds in all (alive for 21, 25, 13 and 7 s), 47 control-plane calls. Afterwards a
list by the name prefix `sc-` returned no sandbox; every create had its stop and its delete.

## Not verified

For the whole branch. Each item is built; none has been shown to work in the way named.

**At the provider**

- **Image mode** (`crabd = "image"`, the config default). No image was pushed to the provider's
  registry or booted from it (risk R13; flow step `template-image`, which needs a credential
  that can push). With it: the command user of a custom image, whether the default sandbox user
  has no `sudo` there (review L1), `USER` and `WORKDIR`, the time until an image is ready, the
  `image_not_ready` answer.
- **The spawn target of 2 s.** 5.8 to 8.2 s in upload mode through a relay. No run without the
  relay, none in image mode (flow step `e2e-live` stays open).
- **The soak** (flow step `soak`, deferred): more than a few sandboxes at once, a sandbox or a
  connection older than a few minutes through Sandcrab, a connection idle for 2 h, forced
  network drops, a long process across a drop, a create burst into the quota, a mass destroy
  through the delete limiter, a server killed with sandboxes alive and the reap that follows,
  cost. Risks R1 (second half), R5, R6 (past 40 minutes), R9 stay open.
- **A real `429` and a real `402`.** Neither body was ever recorded (R14); the mapping is tested
  against assumed bodies and the provider SDK's reading of `Retry-After`.
- **`sandcrab server` with `backend = "vercel"` against the real provider**, and the TypeScript
  SDK through it. Both ran on the stand-in provider only, where nothing is read-only and the
  provider's errors are the stand-in's.
- **Paid plans**: sessions past 45 minutes, more than 10 sandboxes, more than 1 vCPU per
  sandbox, a region other than `iad1`.
- **The seal against a determined sandbox user, on the provider** (review M2): live, a direct
  write, `sudo -n` and `umount` are refused; a write through a handle taken before the seal and
  a rename of a parent are shown on a Linux host as root, not in a provider sandbox.
- **A hostile archive from a real guest.** An honest `crabd` cannot emit `..` entries, so live
  the attack is a hostile tree; the crafted archives are unit and fake-provider tests.
- **`token_file`** at the provider: every live run passed the token through the environment.
- **The provider's own guarantees**: isolation between its microVMs, its egress enforcement
  beyond the probes of the e2e, its TLS termination.

**On hosts**

- **macOS**: the mirror's rule against another spelling of an ignored name on a real
  case-insensitive filesystem (review M1; the test for it skips on Linux), and every Rust test
  of this branch on `mac-m2`. libkrun and Docker Desktop were not rerun there against protocol
  0.4 and server API 1.1.
- **arm64**, on any system.
- **`crabd` over vsock loopback** (two cases; see above).
- **Several uids on one server** with synced mounts: refused by design (review H1); the
  long-term fix does not exist, and its race was argued, not reproduced.

**In CI**

- **`e2e-vercel.yml`** has never run: the environment `vercel-e2e` and its secrets do not exist.
- **The job `sdk-typescript` of `ci.yml`**, and the whole of `ci.yml` and `e2e.yml` for this
  branch: nothing was pushed, so no hosted runner has built it. The suites above are the same
  commands run by hand.

**Not looked at**

- Dependencies added by the flow (`tokio-tungstenite`, `tokio-rustls`, `webpki-roots`, `httparse`,
  `sha1_smol`, `globset`, `flate2`) were not audited.
- `sandcrab-bench` has no vercel scenario; no benchmark of this backend exists beyond the
  `E2E-METRIC` lines above.
