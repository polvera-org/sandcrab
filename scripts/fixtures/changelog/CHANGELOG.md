# Changelog

All notable changes to Sandcrab. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).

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
