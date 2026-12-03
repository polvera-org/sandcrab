# Vercel backend: QA and security review

Scope: everything `feat/vercel-backend` (tip `b13d46e`) adds over `main`: `sandcrab-archive`, the
`workspace.import` / `workspace.export` verbs and `crabd prepare` / `seal` / `serve --ws` in the
guest, the sync engine, staging and commit in `sandcrab-core`, the reconnecting control client,
`sandcrab-backend-vercel`, the server on a syncing backend (server API 1.1), the CLI and the
TypeScript SDK. Read against `docs/design/cloud-backend-vercel.md`. The review read the code, not
the step reports.

Posture: an MVP for one to three trusted users, strict wherever an untrusted party is involved:
the sandbox guest, the public sandbox port, and a server client of another uid.

Each finding says whether it was **confirmed** (by reading the code, or by running something) or
is **suspected**. No live provider call was made and no credential was used.

## Status after `review-fixes`

Every finding of medium severity and up is fixed on `feat/vb-review-fixes`, each with a test
that fails without the fix. The text of the findings below is the review as written; this
table says what became of each.

| Id | State | Commit | What was done | What remains |
| :-- | :-- | :-- | :-- | :-- |
| H1 | **closed** (short-term fix) | `d531bc2` | A create with a synced mount, and `sandbox.sync`, are refused with `POLICY_UNENFORCEABLE` unless the peer uid is the server's effective uid. Per-uid ownership unchanged. `docs/server.md`: one server per user on a backend that syncs | The path-based walk (consequence 2) is **not** changed: with one uid on both sides the swap is a race against oneself. Filed in the ROADMAP backlog with the long-term fix (host I/O as the client's uid, walk by descriptor) |
| H2 | **closed** | `b2965c8` | A guard beneath the tar reader follows the framing: a long-name or long-link entry over the path limit, and every pax or GNU sparse entry, is refused at its header; at most two extension entries in a row. One function, so it holds for the host and for `crabd` | Nothing |
| M1 | **closed** | `a076c6a` | The mirror fails when a staged name resolves to a host entry listed under another spelling (case, NFC/NFD), and on macOS when a name matches an ignore pattern only with case ignored. New: git's control files are kept on the host by default (`.git` is not in the default ignore set, which is empty) | Not run on a real case-insensitive filesystem by this step (the test for it skips on Linux). Creation of a normalisation variant of a non-ASCII ignored name that does not exist on the host yet is not detected. Backlog |
| M2 | **closed** | `86499b1` | `crabd prepare` starts `crabd serve` in `/`, never in the default cwd; `crabd seal` refuses a directory whose owner may rename an ancestor above its parent | On the provider it is still **not run live**: the fix is shown in a private mount namespace on the build host, as root with a second user. The live e2e should gain both checks (backlog) |
| L1 | **closed** | `9859196` | `[vercel] command_user_uid` (default 1000) is refused as a caller's `user` and as `sandbox_user` unless `allow_command_user = true` | That `1001:1001` has no `sudo` on a custom image is still R13 |
| L2 | **verified, documented**; hardening in the backlog | `7752444` | The create request itself carries the name `sc-<instance>-<id>` and the instance tag, so each of the three windows leaves a sandbox that `reap_orphans` finds at the next start and that the provider stops at the session timeout. Stated at the create call | Drop guard around create, 5xx treated like a lost answer, a reap while the server runs (it must know the creates in flight). Backlog |
| L3 | **closed** | `b2965c8` | The same guard counts the content of every entry, ignored or not, against `max_total_bytes` as it passes; with gzip beneath, that bounds the decompressed stream | Nothing |
| L4 | **commented**; fix in the backlog | `b2965c8`, `a076c6a` | Both sites say why the path-based calls are safe today (private staging; one uid) | The descriptor-based walk, with H1's long-term fix |
| N1 | **done** | `a076c6a` | `sandcrab-core/src/sync.rs` says that "the guest" is whoever answers on the port | Nothing |
| N2 | **done** | `7752444` | `hello_start_id` says it is a restart detector, not a security control | Nothing |
| N3 | **done** | this commit | `docs/hosting.md` §6 states, and the design's owner decision 1 points to, what `multi_tenant_safe = true` rests on, and where it stops | Nothing |
| N4 | **done** | this commit | `docs/server.md`: the provider API goes through `HTTPS_PROXY` when set, the sandbox port does not | Nothing |
| N5 | **done** | `a076c6a`, this commit | `docs/server.md` ("What a copy back never writes") | Nothing |

Decisions taken in this step, beyond the review's smallest fixes:

- **H2:** pax is refused outright, not capped at 64 KiB. The packer writes GNU headers only,
  and a pax `size` record changes how the following bytes are framed, which the guard would
  have to parse too.
- **M1:** `.git` is **not** in the default ignore set (the set is empty, so that `git` works
  in a sandbox). A rule that only protects ignored paths therefore leaves `.git/hooks` and
  `.git/config` open to every read-write synced mount. The mirror of core's sync now keeps
  `hooks/`, `config`, `config.worktree` and `commondir` of every `.git` directory (also
  beneath `modules/` and `worktrees/`) as they are on the host, and logs a warning when the
  sandbox changed one. `[sync] allow_git_control_writes = true` turns it off. It does not
  cover a managed directory without ignore patterns (swapped as a whole), the Firecracker
  drive copy, or anything else in a tree that a host tool may run.
- **M2:** the second way (renaming a directory above the mount) is closed in `seal` by
  refusing, not in core by `INVALID_SPEC`: the guest knows its own filesystem, and a mount
  point directly inside a read-write mount is safe (it cannot be renamed), so only deeper
  nesting is refused.

## Verdict

**Not fit to merge as is. Fit to merge after H1, H2 and M1 are fixed**; M2 needs a fix or a written
decision. Nothing found calls the design into question: the three fixes are local (one policy
check in the server, one bounded reader under the tar reader, one name check in the mirror).

The parts that face the internet are in good shape. The public port serves nothing before the
`auth` frame, the pre-auth budget is small and bounded, the token is 256 bits from the OS CSPRNG,
compared in constant time, sent only over TLS with webpki roots, and redacted in `Debug`, errors
and logs. The unpacker refuses traversal, absolute paths, hard links, special files and setuid
bits, and a symlinked parent. Reconnect never resends a request that was written. No backend
fallback exists anywhere.

The two high findings are both about the direction the design trusts least and tests least: what
the host does with its own privileges on behalf of a client (H1), and what a hostile guest can make
the host buffer (H2).

| Id | Severity | Title | Status |
| :-- | :-- | :-- | :-- |
| H1 | high | A server that runs as another uid than its client reads and writes synced mounts with its own rights | confirmed by reading |
| H2 | high | Memory bomb: a tar extension entry is buffered whole before any limit applies | confirmed by running |
| M1 | medium | Ignore set bypassed by case folding on a case-insensitive host filesystem | confirmed by reading, not run |
| M2 | medium | The seal of a read-only mount is undone through a directory handle taken before the seal | mechanism confirmed by running; on the provider suspected |
| L1 | low | A caller-chosen `user` can be the provider's command user, who has `sudo` | confirmed by reading |
| L2 | low | Windows in which a provider sandbox is created but not tracked | confirmed by reading |
| L3 | low | No cap on decompressed bytes of ignored entries, and none on the stream as a whole | confirmed by reading |
| L4 | low | The dir-mode pass of `unpack_safe` and the mirror use path-based calls | confirmed by reading |
| N1 | note | Inside the sandbox, the token is readable by the sandbox user: "the guest" means "whoever answers on the port" | confirmed by reading |
| N2 | note | `start_id` is a restart detector, not a security control | confirmed by reading |
| N3 | note | What `multi_tenant_safe = true` rests on | confirmed by reading |
| N4 | note | The provider token travels through an environment proxy if one is set | confirmed by reading |
| N5 | note | Guest symlinks are recreated verbatim on the host | confirmed by reading |

## Findings

### High

**H1. A server that runs as another uid than its client reads and writes synced mounts with its
own rights.**
`crates/sandcrab-server/src/control.rs:494-512`, `crates/sandcrab-archive/src/pack.rs:97-154,286-308`,
`crates/sandcrab-core/src/sync/commit.rs:234-335`, `crates/sandcrab-core/src/manager.rs:836`.

*What is wrong.* On a live-mount backend the sandbox runs as the client's uid, so the kernel
applies the client's file permissions to everything a mount exposes. On a syncing backend the
server process itself packs the host directory and writes the result back, and the client's uid
plays no part:

```rust
let synced_only = shared.sandcrab.backend_capabilities().syncs_workspaces();
let user = match &p.user {
    Some(u) => Some(u.parse::<UserSpec>()...),
    None if synced_only => None,
    None => Some(UserSpec::new(peer.uid, peer.gid)),
};
...
if !synced_only { check_other_user(cfg, peer, user)?; }
```

Nothing else checks that the peer may read (or, for `rw`, write) the directory it names: the
mount policy checks the allowed roots only. `docs/server.md` documents a root service and says
that files copied back belong to the server's user.

Two consequences, the first without any race:

1. *No race.* Client B names a directory under a shared allowed mount root that B cannot read
   itself (another user's `0700` directory, or a `0600` file in a directory B can list). The
   server packs it and uploads it to B's sandbox, where B reads it. With `rw`, `sandbox.sync`
   mirrors B's sandbox tree over it: files replaced and deleted with the server's rights.
2. *Race.* The host walk is by path beneath a root that is verified once by dev/ino
   (`HostSide::verify`). `push_children` does `fs::read_dir(dir)` and `symlink_metadata(abs)`, and
   `O_NOFOLLOW` covers the last component only. A client that owns the mounted directory swaps a
   subdirectory for a symlink between the `lstat` and the `read_dir`: the server reads any
   directory on the host into the client's sandbox. On the way back `mirror_level` does
   `read_dir(target)`, `remove_file`, `rename`, `remove_dir_all` and
   `set_permissions(&t)` (which follows symlinks) by path: the same swap makes the server delete,
   replace or `chmod` outside the mount.

This is the same class as B1 of the server and SDK review, reopened by moving the I/O from the
sandbox to the server.

*Failure scenario.* A two-user host with the server as a root systemd service and a shared mount
root: user B reads user A's private project, or with the race `/etc/shadow`, and can delete files
anywhere the server can.

*Not affected.* A server that runs as the same uid as its only client (the documented macOS and
single-user setup): the server has exactly the client's rights.

*Smallest fix.* The vercel backend needs no root. On a syncing backend, refuse a synced mount when
the peer uid is not the server's effective uid (`POLICY_UNENFORCEABLE`, naming the reason), and say
so in `docs/server.md`. Later, if a root server must serve several uids: do the host I/O as the
client's uid, and walk by file descriptor (`openat` with `O_NOFOLLOW`, or `openat2` with
`RESOLVE_BENEATH`) in both `pack_tree` and the mirror.

*Test idea.* Server test with a fake peer uid different from the process uid: a synced mount is
refused. For the race: a hook in `pack_tree` between the `lstat` and the `read_dir` that swaps the
directory for a symlink to a sibling outside the root; nothing from the sibling may be in the
archive.

**H2. Memory bomb: a tar extension entry is buffered whole before any limit applies.**
`crates/sandcrab-archive/src/unpack.rs:185` (the `entries()` loop), `crates/sandcrab-archive/src/gzip.rs`
(the decompressing reader), `crates/sandcrab-core/src/sync.rs` (`receive`).

*What is wrong.* `unpack_safe` iterates with `Archive::entries()`. For a GNU long-name, GNU
long-link or pax extension entry the `tar` crate (0.4.46) reads the whole entry body into a `Vec`
inside `next()`, before it yields the next real entry. `UnpackLimits` (`max_path_len`,
`max_file_bytes`, `max_total_bytes`, `max_entries`) are applied to what `entries()` yields, so
they never see that body. Nothing caps the decompressed stream either, and gzip compresses a run
of one byte about a thousandfold.

*Failure scenario.* The sandbox user controls what answers on the sandbox port: it can read the
token file and replace `crabd` (N1), and every sync opens a fresh connection. It answers
`workspace.export` with a small ack and a gzip stream whose first tar header is a long-name entry
of several GiB. The server allocates that much and is killed by the OOM killer, which ends every
run of every client (a server restart ends every run). The sync deadline (30 s plus a term from
the acked size) does not help: a few MiB of gzip are enough.

*Evidence (run).* A scratch test fed `unpack_safe` one `GNULongName` header of size 1 GiB followed
by 1 GiB of `a`, with `max_total_bytes` and `max_file_bytes` at 1 MiB and `max_entries` at 10. On
the Linux build host:

```
REVIEW result=Err(Rejected("corrupt entry: members found describing a future member but no future member found"))
       hwm_before_kb=3380 hwm_after_kb=1576168
unpack_safe buffered 1535 MiB for a 1 MiB limit
```

The call does fail, but only after the peak resident set grew by 1.5 GiB. The test file was not
committed.

*Smallest fix.* Two parts, both in `sandcrab-archive`:

1. Put a counting reader under the tar reader that fails once it has yielded more than
   `max_total_bytes` plus a bounded header allowance (for example `max_entries` × 1536 bytes plus
   64 KiB). That bounds every case, including ones not thought of.
2. Reject an extension entry whose declared size is above `max_path_len` (pax: a fixed cap such
   as 64 KiB) before its body is read: iterate with `entries()?.raw(true)` and resolve long names
   in `unpack_safe`, or check each 512-byte header in the counting reader.

The guest's `workspace.import` uses the same function; the host is trusted there, so it is
covered by the same fix and is not a finding on its own.

*Test.* The scratch test above, asserting an early `Rejected` and a peak growth under a few MiB.

### Medium

**M1. Ignore set bypassed by case folding on a case-insensitive host filesystem.**
`crates/sandcrab-core/src/sync/commit.rs:250-256`, `crates/sandcrab-archive/src/ignore.rs`.

*What is wrong.* The ignore set exists so that sync out never touches paths such as `.git/` or
`node_modules/` on the host. Matching is by bytes (`globset`, case-sensitive). The host filesystem
on macOS (APFS by default) is not. The guest sends `.GIT/hooks/pre-commit`: `unpack_safe_ignoring`
keeps it, because `.GIT` does not match `.git/`. In `mirror_level`, `symlink_metadata(target/.GIT)`
resolves to the host's `.git`, `ignore.matches(".GIT", true)` is false, and the mirror recurses:
it deletes what the guest tree lacks and writes what it has, inside a directory the user ignored.

*Failure scenario.* A user on macOS mounts a repository `rw` with `.git/` ignored and runs an
untrusted agent. The agent writes `.GIT/hooks/pre-commit`. After the next sync the host
repository has a hook that runs on the user's next commit: code execution on the host, outside
the sandbox. With `node_modules/` the same gives a replaced dependency. Unicode normalisation
(NFC against NFD names) is the same problem.

*Not affected.* Linux hosts with a case-sensitive filesystem. No ignore set: nothing to bypass
(the guest may write those paths anyway).

*Smallest fix.* In `mirror_level`, when `tmd` exists, require that the name is byte-for-byte in
the listing of `target` already read at line 239; if it is not, the name aliases another entry:
fail the mount's sync with an error that names both. Optionally also match the ignore set
case-insensitively when the host root is on a case-insensitive filesystem.

*Test idea.* On macOS (or with an injected "names alias" predicate on Linux): target has ignored
`cache/keep`, staging has `Cache/evil`; the sync fails and `cache/` is unchanged.

**M2. The seal of a read-only mount is undone through a directory handle taken before the seal.**
`crates/sandcrab-guest/src/prepare.rs` (order of start and seal), `crates/sandcrab-core/src/mounts.rs:151-158`
(`default_cwd`), `crates/sandcrab-guest/src/supervise.rs:838`.

*What is wrong.* A read-only synced mount is a writable directory that is filled by
`workspace.import` and then sealed with a read-only bind mount over itself. A bind mount covers a
path, not the directory: a working directory or an open descriptor taken before the seal still
refers to the underlying writable mount.

`crabd serve` starts before the import and the seal, with the default cwd as its working
directory. The default cwd is the `default_cwd` argument, else the first writable mount, else the
template workdir. So when a caller sets `default_cwd` to a read-only mount (or to a directory
inside one), or when the template workdir is where a read-only mount lands, `crabd` itself holds
an unsealed reference, and it runs as the sandbox user: any tool can write through
`/proc/<pid of crabd>/cwd/`.

A second way needs no cwd: when the parent of a sealed mount point is writable by the sandbox user
(a read-only mount nested in a read-write one, or a parent the image gives to that user), the
user renames the parent and builds a writable copy at the old path.

*Evidence (run).* The mechanism, on the Linux build host in a private mount namespace (a process
with its cwd in the directory, then `mount --bind` and `mount -o remount,bind,ro,nosuid,nodev`):

```
touch: cannot touch '.../ws/direct': Read-only file system     direct_rc=1
touch /proc/$P/cwd/via_cwd                                      via_cwd_rc=0
```

Whether `crabd`'s cwd lands in a read-only mount on the provider depends on the spawn sequence and
was not run live: **suspected** there. The live e2e covers a direct write, `sudo -n` and `umount`
only.

*Impact.* The copy in the sandbox stops being read-only. The host directory is never written back
(a `ro` mount is not synced out), so the damage is to what later tools in the same sandbox read:
an agent that relies on a read-only reference tree can be fed a changed one by an earlier step.

*Smallest fix.* Refuse a `default_cwd` at or under a read-only synced mount, and a read-only synced
mount nested under a read-write one or equal to the template workdir (`INVALID_SPEC`); or have
`crabd serve` start in `/` and `chdir` per tool only. In `crabd seal`, check that the parent of the
mount point is owned by root and not writable by the sandbox user. Add both to the live e2e.

### Low

**L1. A caller-chosen `user` can be the provider's command user, who has `sudo`.**
`crates/sandcrab-backend-vercel/src/backend.rs:442`, `crates/sandcrab-backend-vercel/src/config.rs:362`,
`crates/sandcrab-server/src/control.rs:509`.
`spec.user.unwrap_or(self.config.sandbox_user)`: the config refuses uid 0 for `sandbox_user`, and
the server refuses uid 0 without `allow_root_user`, but uid 1000 (the provider's command user on
the managed image, with password-less `sudo`) is accepted from any client, since
`check_other_user` is skipped on a syncing backend. Tools then run with `sudo`: the seal is undone
with `umount`, and `crabd` can be replaced as root. The boundary to the host is unchanged (it is
the provider's microVM), so this is low. *Fix:* refuse a `user` whose uid is the provider command
user's (a config field with default 1000), or accept only `sandbox_user` unless the config allows
others. That the default `1001:1001` has no `sudo` on a custom image is not verified (R13).

**L2. Windows in which a provider sandbox is created but not tracked.**
`crates/sandcrab-backend-vercel/src/backend.rs:749-760,162-163`.
(a) A spawn future dropped while `client.create(...)` is in flight (client disconnect, server
shutdown) leaves a sandbox nobody tracks. (b) Cleanup by name runs after transport, timeout and
decode errors, not after a 5xx that created the sandbox anyway. (c) `Shared::remove` takes the
sandbox out of `live` before stop and delete; if both fail it is untracked. In every case the
provider timeout (TTL + 120 s) and the reap by name prefix at the next start remove it, so the cost
is bounded spend. *Fix:* a drop guard around create that removes by name; treat 5xx like a
transport error; a periodic reap by prefix (the server already sweeps every 30 s).

**L3. No cap on decompressed bytes of ignored entries, and none on the stream as a whole.**
`crates/sandcrab-archive/src/unpack.rs:155-260`.
The body of an entry the ignore set drops is skipped without counting against `max_total_bytes`.
It costs time and traffic, not disk or memory, and the deadline ends it. The counting reader of H2
closes it.

**L4. The dir-mode pass of `unpack_safe` and the mirror use path-based calls.**
`crates/sandcrab-archive/src/unpack.rs:322-324`, `crates/sandcrab-core/src/sync/commit.rs:269`.
`File::open(&dir)` and `set_permissions(&dir)` follow symlinks. In staging this is safe today only
because the staging directory is private (`0700`, under the state root) and the unpacker never
creates a symlink where it later expects a directory. In the mirror it is part of H1. Worth a
comment at both sites, and the fd-based walk when H1 gets its long-term fix.

### Notes

**N1. Inside the sandbox, the token is readable by the sandbox user.** `prepare.rs:320-334` gives
the token file to the sandbox user with mode `0600`; the directory belongs to the command user, so
`load_token_file` cannot delete it after reading. Any tool can read it, kill `crabd` and listen on
the port itself. That gives nothing inside the sandbox (the user already has everything `crabd`
has), but it fixes the host's threat model: everything that arrives over the port is written by
the sandbox user. H2 and M1 follow from taking that seriously. The design says so; the code
comments in `sync.rs` should too.

**N2. `start_id` is a restart detector, not a security control.** `reconnect.rs:284-285` compares
only when both sides have one, and the value is not secret. Fine for its purpose (`may_have_run`
after a `crabd` restart); it must not be cited as protection against an impostor.

**N3. What `multi_tenant_safe = true` rests on.** Solely on: the provider's microVM boundary
between sandboxes; default-deny egress; one 256-bit token per sandbox, never reused; and the host
treating everything from the guest as hostile. The last one is where H1, H2 and M1 are. With them
fixed the capability is honest for one server uid per tenant. It is not honest for several uids
on one root server until H1's long-term fix. `hardware_isolated = true`, `supports_snapshots =
false`, `supports_host_dir_mounts = false` and `syncs_workspaces` match the design.

**N4. The provider token travels through an environment proxy if one is set.** `reqwest` honours
`HTTPS_PROXY`; the request is still TLS end to end (CONNECT), so the proxy sees the host only. The
WebSocket connector does not use a proxy. Worth one line in `docs/server.md`.

**N5. Guest symlinks are recreated verbatim on the host.** An absolute or `..` target is stored as
is, never followed by Sandcrab. Same as a live mount, and documented; a host tool that follows
links in a synced tree (an archiver, an editor) is on its own.

## Checked and found fine

- **Public port, before auth** (`crates/sandcrab-guest/src/ws.rs`, `auth.rs`, `preauth.rs`): the
  HTTP upgrade head is capped at 8 KiB and 5 s; pending connections have a fixed budget (16) with
  the oldest evicted; the first message must be `auth` within 2 s; one `Unauthorized` frame
  without detail, then close; messages capped at 1 MiB; refusals are rate-limited in the log.
  Nothing is served and no tool is reachable before the token is accepted.
- **Token**: 32 bytes from `getrandom`, hex; constant-time comparison; `Debug` prints
  `AuthToken(<redacted>)`; uploaded in the bootstrap archive over the provider's TLS API, never on
  a command line; the wss connector uses rustls with webpki roots and the `ring` provider named
  explicitly; plain `ws://` only to loopback (tests). The port URL's host is redacted in errors and
  `Debug`. A replayed `auth` frame needs a TLS break.
- **Credentials in logs and errors**: the provider token is not a flag and not in the config
  file; `token_file` must be `0600`; it is scrubbed from error text and command output;
  `sandcrab doctor` prints the source, never the value (there is a test for it); decode errors
  carry the serde message, not the body.
- **Unpack, host side**: absolute paths, `..`, hard links, device, fifo and socket entries
  refused; a symlink is stored, and a later entry through it is refused; setuid, setgid and sticky
  masked; entry count, file size, total size and path length capped (but see H2); a failed unpack
  leaves the host directory untouched (stage, then commit).
- **Conflict detection**: the fingerprint taken at sync in is compared before commit; `refuse` is
  the default; `overwrite` is explicit; a `ro` mount is never written back. The fingerprint is
  stat-based (size, mtime, ctime, mode), as documented.
- **Quota and payment**: 402 and 403 map to `Unavailable`, 429 to `LimitExceeded` with the retry
  hint; none is retried into a loop; none falls back to another backend.
- **No fallback**: the vercel backend is reachable only through `.vercel(config)` / `--backend
  vercel` / the server's explicit backend; `crabd = "upload"` is explicit and pinned by SHA-256.
- **Reconnect**: a request that was not written is retried; one that was written is answered
  `CONNECTION_LOST` with `may_have_run`; nothing is resent, so no duplicated side effect. Sync
  uses fresh connections and is not retried mid-stream.
- **Server**: `sandbox.sync`, `sandbox.destroy` (with `sync`), `set_ttl` and the process verbs all
  go through the per-uid owner check; the allowed mount roots apply to synced mounts; the liveness
  sweep touches only sandboxes without a connection; `backend_exit` carries `mounts_lost`.
- **TypeScript SDK**: `delivery` and `ignore` leave the wire when they are the default; `sync` is
  gated on the server feature with a clear `UNSUPPORTED_FEATURE`; `destroy({ sync: "skip" })` is
  sent only to a server that knows it; a failed create destroys with `sync: "skip"`;
  `SyncFailedError` and `ConnectionLostError` (`mayHaveRun`) are typed.
- **Invariants (AGENTS.md)**: one guest protocol (the provider's command API is used for
  bootstrap, `prepare` and `seal` only; every tool goes through `crabd`); no vercel code in
  `sandcrab-core`; the SDK and server reach the backend behind the `vercel` feature only;
  `sandcrab-archive` depends on `sandcrab-protocol`, `tar`, `flate2`, `globset`, `rustix`; no new
  `unsafe` in the diff.

## Verification run

On the Linux build host (`kvm-dedicated`), tree at `b13d46e`, own target directory:

| Command | Result |
| :-- | :-- |
| `cargo fmt --all -- --check` | clean (exit 0) |
| `cargo clippy --workspace --all-targets -- -D warnings` | no warnings (exit 0) |
| `cargo test --workspace` | exit 0; 83 test binaries and doc-test sets, all `ok`, 0 failed (ignored e2e tests not run) |
| scratch test for H2 (not committed) | fails as predicted: 1535 MiB buffered for a 1 MiB limit |
| scratch shell test for M2 (not committed) | write through a pre-seal cwd succeeds |

The verification of the fixes is in the report of step `review-fixes`.

## Not reviewed

- Anything live at the provider: the real behaviour of `sudo`, users and mounts on the managed
  image or a custom image (R13), the real error bodies for quota and payment (R14), the provider's
  egress enforcement and link-local reachability, the TLS termination in front of the sandbox port.
- M1 on a real case-insensitive filesystem, and M2 inside a provider sandbox: both rest on reading
  plus a mechanism test elsewhere.
- H1's race was not reproduced; it is argued from the calls used.
- `templates/push-vercel.sh` and `.github/workflows/e2e-vercel.yml` (secret handling in CI) were
  not read line by line; the workflow has never run.
- `sandcrab-bench`, the Docker, Firecracker and libkrun backends beyond the struct-literal changes
  and the move of the staging code out of the Firecracker crate.
- `cargo test --workspace -- --ignored` (Docker, KVM and live e2e) was not run.
- The scale run (step `scale`) does not exist yet, so drop rates, reconnect behaviour under load
  and leaked sandboxes at scale are unmeasured.
- Dependencies were not audited (`tokio-tungstenite`, `tokio-rustls`, `webpki-roots`, `tar`,
  `globset`) beyond the `tar` behaviour behind H2.
