# Changelog

All notable changes to Sandcrab. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).

## [0.4.0] - 2026-12-31

### crabagent
- A command-line session's sandbox has no TTL: it lives until the session ends, instead of being removed under an
  idle session after the 30-minute default (`crabagent acp` already set none) (#24).
- `crabd` is found next to the `crabagent` binary (links resolved, so an installed release finds its own) after
  `--crabd` and `$SANDCRAB_CRABD`, before the cargo build path (#24).

### Rootfs (libkrun, Firecracker)
- A pinned template's cached rootfs is keyed from the host-local pin: a cache hit runs no `docker`, so libkrun starts
  with Docker quit. A miss still asks Docker for the image ID, checks it against the pin and builds (#24).

### Benchmarks
- `sandcrab-bench agent`: `crabagent`'s context and resource baselines with a fake model and a fake MCP server on
  loopback (fixed prefix with 0, 20 and 100 MCP tools, tokens per scripted task, resident memory, start time, binary
  size; tokens counted locally with `o200k_base`, no provider call). Linux numbers for v0.3.0 and proposed targets in
  `docs/bench/agent-baseline.md` (#21).

## [0.3.0] - 2026-12-07

### Release
- Release archives now include a standalone static musl `crabagent` for x86_64 and aarch64 Linux (`crabagent-<version>-<arch>-unknown-linux-musl.tar.gz` with `.sha256`), built by `scripts/package-crabagent-musl.sh` (#15, #17).

### crabagent
- **`crabagent acp --host-sandbox`** (cargo feature `host-sandbox`, on by default): for a host program that already
  isolates `crabagent`, the session's tools run in the agent process through `sandcrab-guest`'s tool code, with no
  backend, template, `crabd`, Docker or `/dev/kvm`. Isolation comes entirely from the caller; the model key is kept out
  of `bash` / `process_start` environments but stays readable by the same user, so callers should pass a proxy token.
  ACP only, never a default or fallback, refused with `--backend` / `SANDCRAB_BACKEND`, `--fake-executor`,
  `--template`, `--network` and `--env`, and announced on stderr at every start. `readOnlyDirectories` holds for the
  file tools. The second deliberate exception to invariant 2 (AGENTS.md §2).
- `sandcrab-guest`: `tools::exec::bash_cancellable` (a `bash` call stopped by a cancel future, partial output kept) and
  `ToolContext::env_remove`.
- `cargo check -p sandcrab-agent --no-default-features` no longer warns about `REAP_PAUSE` (#12).
