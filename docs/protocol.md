# Sandcrab protocol and tool reference

**Use this when** you implement or debug a host, a `crabd`, or a client of `sandcrab server`:
this is the wire contract, not a user guide. The interfaces it serves are the rows of
[execution.md](execution.md#choose-an-interface); the sandbox daemon is [server.md](server.md).

Protocol version **`0.4`** (`sandcrab_protocol::PROTOCOL_VERSION`; `0.2` added the
[`auth`](#authentication-auth) frame and the `UNAUTHORIZED` error code; `0.3` added
[`process.open`](#processes-processopen-and-processcancel), [forwards](#forwards-forwardlisten-forwardaccept-forwardstats),
[`fs.identity`](#fsidentity), `hello` `features` and [version refusal](#versions); `0.4` added
[`workspace.import` and `workspace.export`](#workspace-sync-workspaceimport-and-workspaceexport), the feature
`workspace.sync` and `hello` `start_id`, and removed nothing). This page describes the
wire contract between a host (`sandcrab-core`, the SDK, the CLI) and `crabd`, the guest
daemon inside every sandbox. Every backend speaks it, so Docker, libkrun, Firecracker and the
cloud backend (Vercel Sandbox, over [`--ws`](#transports)) behave the same way. The last section describes the second protocol, between a client (the
TypeScript SDK) and `sandcrab server`: [Server API](#server-api-client--sandcrab-server).

Source of truth: [`crates/sandcrab-protocol/src/`](../crates/sandcrab-protocol/src/) for
types, and [`crates/sandcrab-guest/src/`](../crates/sandcrab-guest/src/) for limits and
behaviour. `sandcrab tools schema` prints the JSON Schema of every tool's input and output
(see [cli.md](cli.md#tools-schema)).

- [Framing](#framing)
- [Envelope](#envelope-json-rpc-20)
- [Authentication: `auth`](#authentication-auth)
- [Handshake: `hello` and `ping`](#handshake-hello-and-ping)
- [Errors](#errors)
- [Tools](#tools)
- [Transports](#transports)
- [Tunnels: `tunnel.open` (port forwarding)](#tunnels-tunnelopen-port-forwarding)
- [Records](#records)
- [Processes: `process.open` and `process.cancel`](#processes-processopen-and-processcancel)
- [Forwards: `forward.listen`, `forward.accept`, `forward.stats`](#forwards-forwardlisten-forwardaccept-forwardstats)
- [`fs.identity`](#fsidentity)
- [Workspace sync: `workspace.import` and `workspace.export`](#workspace-sync-workspaceimport-and-workspaceexport)
- [`crabd prepare` and `crabd seal`](#crabd-prepare-and-crabd-seal)
- [`init.*` control contract (microVMs)](#init-control-contract-microvms)
- [Archive format `sandcrab-tar-v1`](#archive-format-sandcrab-tar-v1)
- [Server API (client ↔ `sandcrab server`)](#server-api-client--sandcrab-server)

## Framing

Every message is one frame:

```text
+----------------------+-------------------------------------------+
| u32 length, big-end. | UTF-8 JSON (one JSON-RPC 2.0 object)      |
| 4 bytes (HEADER_LEN) | `length` bytes, 1 ..= 16 MiB (MAX_FRAME_LEN)|
+----------------------+-------------------------------------------+
```

- `HEADER_LEN = 4`, `MAX_FRAME_LEN = 16 * 1024 * 1024` bytes.
- A zero-length frame or a length above `MAX_FRAME_LEN` is a framing error. `crabd` answers
  with an error response (id `null`) and **closes the connection**, because the stream can
  no longer be trusted to be frame-aligned. Oversized frames are rejected before any
  allocation.
- Invalid JSON inside a well-formed frame gets `-32700` and the connection stays open.
- The codec (`encode_frame`, `FrameDecoder`, `read_frame`, `write_frame`) is synchronous and
  runtime-agnostic; async transports read the 4-byte header, validate it with
  `parse_header`, then read the body.

## Envelope (JSON-RPC 2.0)

`method` is a tool name, `hello` / `ping`, or one of the non-tool methods `process.cancel`,
`fs.identity` and `forward.stats`. `params` is the method's typed params object.

```text
-> {"jsonrpc":"2.0","id":1,"method":"bash","params":{"command":"ls"}}
<- {"jsonrpc":"2.0","id":1,"result":{"exit_code":0,"stdout":"...","stderr":"","truncated":false,"timed_out":false,"duration_ms":4,"signal":null}}
<- {"jsonrpc":"2.0","id":2,"error":{"code":-32004,"message":"not found: ...","data":{"detail":"..."}}}
```

- **Params reject unknown fields** (`deny_unknown_fields`), so a typo in a field name is a
  `-32602`, never silently ignored.
- **Results accept unknown fields**, so an older host keeps working against a newer
  `crabd`. Optional result values are serialized as explicit `null`.
- **Concurrency.** Each request runs in its own task. Responses are written as they
  complete, possibly out of order; match them by `id`. Per connection at most 64 requests
  run at once (`--max-inflight`); beyond that `crabd` stops reading (backpressure). At most
  64 connections are served at once (`--max-connections`).
- **Relative paths** in any tool resolve against the sandbox's default working directory
  (`default_cwd`, reported by `hello`).
- **Connection-level verbs** (`auth`, `tunnel.open`, `process.open`, `forward.listen`,
  `forward.accept`, `workspace.import`, `workspace.export`) may only be the first frame of a connection (after `auth` where a token
  is set). They are not tools, not in `TOOL_NAMES` and not part of `Call`.

## Authentication: `auth`

When `crabd serve` runs with `--auth-token-file <path>`, **every** connection must open with
exactly one `auth` frame, before `hello`, any tool call or `tunnel.open`. This applies to the
first connection, readiness retries, reconnects and every tunnel connection alike.

```text
-> {"jsonrpc":"2.0","id":0,"method":"auth","params":{"token":"<64 hex digits>"}}
<- {"jsonrpc":"2.0","id":0,"result":{}}
... then an ordinary connection: frames, or `tunnel.open` as the next frame ...
```

- The token is 256 bits from the host's OS CSPRNG, hex-encoded (`AuthToken`). It is per
  sandbox.
- `crabd` reads the token file once at start and deletes it when the mount is writable. The
  Docker backend also deletes it on the host, before the sandbox is handed out. So tool
  processes started later cannot read it.
- The comparison is constant-time. A missing, wrong or malformed token, a first frame that
  is not `auth`, EOF, or no frame within 2 s gets one `-32008 UNAUTHORIZED` error frame
  with a generic message. `crabd` then closes the connection without reading anything else.
- **Pre-auth budget.** A connection that has not authenticated yet does not hold one of the
  `--max-connections` slots. Up to 16 connections may be authenticating at once; when a 17th
  arrives, the **oldest** unauthenticated one is closed (not the newcomer). Only an
  authenticated connection takes a slot. So peers without the token cannot starve the host by
  holding idle connections: the host sends `auth` in its first write and is through long
  before a flood can evict it. Refusals are logged at most once a second.
- The host never logs the token: `AuthToken` and `AuthParams` print `<redacted>` in `Debug`.
  `sandcrab_core::AuthConnector` sends the frame on every stream it opens, so no host code
  path can skip it.
- Without `--auth-token-file` there is no `auth` step (microVM vsock, local tests).

The Docker backend always starts `crabd` with a token, on both of its transports (see
[Transports](#transports)). Like `tunnel.open`, `auth` is a connection-level verb, not a tool.
It is not in `TOOL_NAMES` and not part of `Call`.

## Handshake: `hello` and `ping`

| Method | Params | Result |
| --- | --- | --- |
| `hello` | `protocol_version?: string`, `client?: string` (both optional) | `crabd_version`, `protocol_version` (`"0.4"`), `tools: string[]`, `default_cwd`, `features: string[]`, `forward_ports: u16[]`, `start_id?: string` |
| `ping` | `{}` | `{}` |

The host calls `hello` once after connecting; `sandcrab-core` treats the sandbox as ready
when it answers. `ping` is a cheap liveness probe.

`features` (`sandcrab_protocol::features`) lists what this `crabd` can do beyond the tools:
`"process.open"`, `"forward"`, and exactly one of `"tree_kill:subreaper"` or
`"tree_kill:process_group"` (the fallback where a child subreaper is refused; a `setsid`
escapes it). `forward_ports` are the ports this `crabd` forwards. A `crabd` before 0.3 sends
neither; both then read as empty. Check `features` before using a 0.3 method: a `crabd` that
does not list a feature answers its methods `-32601`.

Since 0.4, `"workspace.sync"` in `features` says that this `crabd` serves
[`workspace.import` and `workspace.export`](#workspace-sync-workspaceimport-and-workspaceexport). A host
needs it only when a sandbox has synced mounts. `crabd` 0.4 always lists it; which paths it
serves is set by `--sync-root` (none by default, so every path is refused until one is given).

`start_id` (0.4) identifies one run of the daemon: 128 random bits in hex, chosen once when
`crabd serve` starts and the same on every connection. A host that reconnects compares it with
the value of its first `hello`; a different one means the daemon restarted, so its background
processes and state are gone. It is not a secret. A `crabd` before 0.4 does not send it
(`HelloResult::start_id` is then `None`), and a result without it parses as before.

### Versions

Both sides refuse a peer of another version, so a host and a `crabd` that differ never run a
call:

- **Host:** `sandcrab-core` refuses a `crabd` whose `hello` reports another
  `protocol_version` and closes the connection.
- **`crabd` (since 0.3):** a `hello` whose `protocol_version` differs is answered with
  `-32009 UNSUPPORTED_VERSION`, `data: {crabd, host}` (`HelloParams::check_version`). A
  `hello` without a version is still answered.

In practice the two cannot differ: Docker bind-mounts the host's `crabd` into every
container, the microVM rootfs cache key includes the `crabd` digest, and the vercel backend
uploads a `crabd` it has checked against its SHA-256 pin (or, in image mode, compares
`hello.crabd_version` with its own and destroys the sandbox on a mismatch). After an upgrade
from 0.3, rebuild `crabd` (`scripts/build-crabd.sh`): a 0.4 host refuses the old one.

## Errors

Tool failures are JSON-RPC error objects `{code, message, data?}`. `message` is written for
an LLM reader (what went wrong and, where useful, how to fix the call). `data` carries
structured fields.

| Code | Name (`codes::`) | Meaning | `data` |
| --- | --- | --- | --- |
| -32700 | `PARSE_ERROR` | Invalid JSON | `{detail}` |
| -32600 | `INVALID_REQUEST` | Not a JSON-RPC request object (or a framing error) | `{detail}` |
| -32601 | `METHOD_NOT_FOUND` | Unknown method / tool | `{detail}` |
| -32602 | `INVALID_PARAMS` | Bad params (serde message, unknown field, bad regex, ...) | `{detail}` |
| -32603 | `INTERNAL_ERROR` | Daemon error (e.g. a panicking handler, for that request only) | `{detail}` |
| -32001 | `EXECUTION_FAILED` | The tool ran but failed (I/O, spawn failure, destination exists, ...) | `{detail}` |
| -32002 | `TIMED_OUT` | Time budget exceeded | `{timeout_ms}` |
| -32003 | `PATH_NOT_ALLOWED` | Forbidden path (e.g. `file_delete` of `/`) | `{detail}` |
| -32004 | `NOT_FOUND` | File, directory, process or search string not found | `{detail}` |
| -32005 | `AMBIGUOUS_EDIT` | `file_edit` matched more than once without `replace_all` | `{path, occurrences}` |
| -32006 | `TOO_LARGE` | Input or output over a size limit | `{size, limit}` |
| -32007 | `UNIMPLEMENTED` | Tool not implemented by this daemon / backend | `{detail}` |
| -32008 | `UNAUTHORIZED` | The connection did not authenticate ([`auth`](#authentication-auth)); `crabd` closes it | `{detail}` |
| -32009 | `UNSUPPORTED_VERSION` | `hello` from a host of another protocol version ([Versions](#versions)) | `{crabd, host}` |
| -32010 | `SPAWN_FAILED` | `process.open`: the program could not be started. The sandbox works; retrying will not help | `{errno, what}`; `errno` such as `"ENOENT"`, `"EACCES"`, `"ENOEXEC"`, `"ENOTDIR"`; `what` is `"program"` or `"cwd"` |
| -32011 | `LIMIT_EXCEEDED` | `process.open`: a sandbox-wide limit is reached | `{what, limit}`, e.g. `{"what": "processes", "limit": 64}` |
| -32012 | `CANCELLED` | `process.open`: a `process.cancel` for its id arrived before the program started | `{detail}` |

Unknown codes are preserved verbatim (`ProtocolError::Other`).

The SDK's LLM bridge (`Sandbox::tool_dispatch`, used by crab and by `sandcrab tool`)
reports the same errors as `{"error": {"code": "<snake_case>", "message": "..."}}` with
stable string codes: `parse_error`, `invalid_request`, `unknown_tool`, `invalid_params`,
`internal_error`, `execution_failed`, `timed_out`, `path_not_allowed`, `not_found`,
`ambiguous_edit`, `too_large`, `unimplemented`, `unauthorized` (fatal), `unsupported_version`
(fatal), and `tool_error` for unknown numeric codes and the `process.open` errors (which a
tool call never returns).

Note: a `bash` timeout is **not** an error. It returns a normal result with
`timed_out: true` and the output captured so far.

## Tools

16 tools (`TOOL_NAMES`): `bash`, `file_read`, `file_write`, `file_edit`, `file_delete`,
`file_move`, `list_dir`, `glob`, `grep`, `process_start`, `process_poll`,
`process_stdin`, `process_kill`, `process_list`, `upload`, `download`.

All file and search tools are native Rust inside `crabd` (`ignore`, `globset`,
`grep-searcher`, `similar`); nothing shells out to `sed`, `grep` or `find`.

**Path policy.** `crabd` has no path jail: tools can touch anything the `crabd serve` uid
can reach inside the sandbox. The isolation boundary is the container or microVM, and
host-side workspace guards (traversal, symlinks) live in `sandcrab-core`.

### Default limits

From `sandcrab_guest::Limits::default()` and `sandcrab_protocol::limits`:

| Limit | Value |
| --- | --- |
| `bash` default timeout | 120 000 ms (2 min) |
| `bash` max timeout | 3 600 000 ms (1 h); larger values are capped |
| `bash` output kept per stream | 32 KiB (16 KiB head + 16 KiB tail, with a `[... N bytes truncated ...]` marker) |
| Timeout teardown | SIGTERM to the process group, 500 ms grace, then SIGKILL |
| Background processes tracked | 64 |
| Unpolled output buffered per process stream | 1 MiB (oldest bytes dropped, `truncated` set) |
| `file_read` default lines | 2 000 |
| `file_read` max line length | 2 000 chars (cut lines end with `… [line truncated]`) |
| Binary sniff window | first 8 KiB (NUL byte or invalid UTF-8 → binary) |
| `upload` / `download` / `file_edit` file size | 10 MiB (`MAX_TRANSFER_BYTES`) |
| `file_edit` diff | 16 KiB |
| `list_dir` entries | 1 000; `depth` capped at 32 |
| `glob` results | 1 000 |
| `grep` matches | 500 total, 100 per file; lines cut at 500 chars; `context_lines` capped at 20 |

### `bash`

Run `bash -c <command>` to completion. stdin is `/dev/null`.

| Param | Type | Default | |
| --- | --- | --- | --- |
| `command` | string | required | Pipes, redirects, `&&`, multi-line scripts allowed |
| `cwd` | string | `default_cwd` | Missing directory → `NOT_FOUND` |
| `env` | map string→string | `{}` | Extra variables for this command only |
| `timeout_ms` | u64 | 120000 | Capped at 1 h |

Result: `exit_code` (`null` if killed by a signal), `signal`, `stdout`, `stderr`,
`truncated`, `timed_out`, `duration_ms`.

The command leads its own process group. On timeout the whole group gets SIGTERM, then
SIGKILL after 500 ms (`killpg`), so grandchildren die too. When `bash` exits normally,
anything it left running in its group (`server &`) is SIGKILLed: use `process_start` for
long-lived work. Known limitation: a descendant that leaves the group (`setsid`) escapes
the group kill; sandbox teardown is the backstop.

### `file_read`

| Param | Type | Default |
| --- | --- | --- |
| `path` | string | required |
| `offset` | u64, 1-based | 1 |
| `limit` | u64 | 2000 |

Result: `content` (lines formatted `{n:>6}\t{line}` like `cat -n`, joined with `\n`),
`total_lines`, `start_line`, `end_line`, `truncated` (more lines after `end_line`, or a line
was cut), `is_binary` (then `content` is empty).

Streams the file line by line, so there is no file-size cap: any page of a huge log can be
read. CRLF is shown without the `\r`. `offset` or `limit` of 0 → `INVALID_PARAMS`. A
directory → `EXECUTION_FAILED` (use `list_dir`).

### `file_write`

| Param | Type | Default |
| --- | --- | --- |
| `path` | string | required; parent directories are created |
| `content` | string | required |
| `append` | bool | false |

Result: `path` (absolute), `bytes_written`, `created`.

Overwrites are atomic: a temp file `.<name>.<random>.crabd-tmp` in the same directory is
written, fsynced, given the old file's mode (new files get 0644) and renamed over the
target. Symlinks are followed; the link itself is kept.

### `file_edit`

| Param | Type | Default |
| --- | --- | --- |
| `path` | string | required |
| `old_string` | string | required, exact text including whitespace |
| `new_string` | string | required, must differ from `old_string` |
| `replace_all` | bool | false |

Result: `replacements`, `diff` (compact unified diff, about 3 context lines, capped at
16 KiB).

Zero matches → `NOT_FOUND` (re-read the file). More than one match without `replace_all` →
`AMBIGUOUS_EDIT {path, occurrences}`, file untouched. Empty or identical strings →
`INVALID_PARAMS`. On CRLF files, an `old_string` with bare `\n` is retried as `\r\n`. Files
over 10 MiB → `TOO_LARGE`; non-UTF-8 → `EXECUTION_FAILED`. Writes are atomic.

### `file_delete`

| Param | Type | Default |
| --- | --- | --- |
| `path` | string | required |
| `recursive` | bool | false; required for directories |

Result: `path`, `kind` (`file` \| `dir` \| `symlink` \| `other`). Symlinks are removed, never
followed. `/` → `PATH_NOT_ALLOWED`.

### `file_move`

| Param | Type | Default |
| --- | --- | --- |
| `from` | string | required |
| `to` | string | required; parent directories are created |
| `overwrite` | bool | false |

Result: `from`, `to` (absolute). Existing destination without `overwrite` →
`EXECUTION_FAILED`. Cross-device moves fall back to copy + delete. Moving a directory into
itself → `INVALID_PARAMS`.

### `list_dir`

| Param | Type | Default |
| --- | --- | --- |
| `path` | string | `default_cwd` |
| `depth` | u64 | 1 (direct children); max 32 |
| `respect_gitignore` | bool | true |

Result: `entries[]` of `{path (relative), kind, size (0 for dirs), mode}`, depth-first,
directories first then by name; `truncated` when the 1 000-entry cap is hit.

### `glob`

| Param | Type | Default |
| --- | --- | --- |
| `pattern` | string | required, e.g. `**/*.rs` |
| `root` | string | `default_cwd` |
| `respect_gitignore` | bool | true |

Result: `paths[]` (relative to `root`, files only, sorted), `truncated`. `*` never crosses
`/`: `*.rs` matches top-level files only, `**/*.rs` is recursive. Bad pattern →
`INVALID_PARAMS`.

### `grep`

| Param | Type | Default |
| --- | --- | --- |
| `pattern` | string | required; Rust regex syntax |
| `root` | string | `default_cwd`; may be a single file |
| `glob` | string | none; without `/` it matches file names at any depth (`*.ts`), else root-relative paths |
| `literal` | bool | false |
| `case_insensitive` | bool | false |
| `context_lines` | u64 | 0; max 20 |

Result: `matches[]` of `{path, line_number, line, context_before[], context_after[]}`,
grouped by file (sorted), in line order; `truncated`. Binary and unreadable files are
skipped. Bad regex → `INVALID_PARAMS`.

**Walk rules for `list_dir`, `glob` and `grep`:** symlinks are not followed, `.git` is
always skipped, other hidden files are included. `respect_gitignore` applies `.gitignore`
(nested and in parent directories), `.ignore` and `.git/info/exclude`, inside or outside a
git repo; the user's global git excludes are never read.

### `process_start`

| Param | Type | Default |
| --- | --- | --- |
| `command` | string | required, run with `bash -c` in the background |
| `cwd` | string | `default_cwd` |
| `env` | map | `{}` |
| `pty` | bool | false; attach a pseudo-terminal (24x80, `TERM=xterm-256color` unless set) |

Result: `process_id` (opaque, e.g. `p-1`), `pid`. Returns immediately. With 64 tracked
processes, exited ones are evicted first; if all 64 are running → `EXECUTION_FAILED`.

### `process_poll`

Params: `process_id`. Result: `running`, `exit_code`, `signal`, `stdout` and `stderr`
produced **since the previous poll** (PTY output arrives on `stdout`), `truncated` (the
1 MiB buffer overflowed between polls). The poll that first reports `running: false` also
carries the last output. Unknown id → `NOT_FOUND`.

### `process_stdin`

Params: `process_id`, `data` (end with `\n` to submit a line). Result: `bytes_written`.
Exited process or closed stdin → `EXECUTION_FAILED`; a write blocked for 10 s fails the
same way. `process_stdin` has no EOF/close operation; for a program that reads stdin to its
end, use [`process.open`](#processes-processopen-and-processcancel) with `stdin: "pipe"`.

### `process_kill`

Params: `process_id`, `signal` (`TERM` default, `INT`, `KILL`), sent to the whole process
group. Result: `was_running` (killing an exited process is not an error). Use `TERM` or
`KILL` to stop a process reliably: non-interactive bash ignores SIGINT in background jobs.

### `process_list`

Params: `{}`. Result: `processes[]` of `{process_id, pid, command, running, exit_code, pty}`,
oldest first.

### `upload`

| Param | Type | Default |
| --- | --- | --- |
| `path` | string | required; parent directories are created |
| `content_base64` | string | required; standard alphabet, padded; at most 10 MiB decoded |
| `mode` | u32 (decimal, e.g. 493 for 0755) | 420 (0644); above 0o7777 → `INVALID_PARAMS` |
| `overwrite` | bool | false |

Result: `path`, `bytes_written`, `created`. Atomic write. Existing file without `overwrite`
→ `EXECUTION_FAILED`.

### `download`

| Param | Type | Default |
| --- | --- | --- |
| `path` | string | required |
| `max_bytes` | u64 | 10485760 (10 MiB), also the cap |

Result: `path`, `content_base64`, `size`, `mode`. The size is checked before reading;
over the limit → `TOO_LARGE`. Single files only; `tar.zst` transfer is not implemented yet.

## Transports

The same frames run over every transport.

| Transport | Used by | Details |
| --- | --- | --- |
| Unix socket | Docker (`unix` transport, Linux default) | `crabd serve --unix /run/sandcrab/crabd.sock --auth-token-file /run/sandcrab/auth-token`. The directory is a per-sandbox host directory bind-mounted into the container; the socket is chmod 0660 and `crabd` runs as the host user's uid. A stale socket is replaced on start. |
| TCP via `crabd relay` | Docker (`tcp` transport, macOS / Docker Desktop default) | `crabd serve --unix /opt/sandcrab/sock/crabd.sock --auth-token-file /run/sandcrab/auth-token` in the sandbox; the token's host directory is mounted read-only and the socket lives in a per-sandbox tmpfs volume. A relay container runs `crabd relay --tcp 0.0.0.0:7070 --unix /opt/sandcrab/sock/crabd.sock`, published on host `127.0.0.1` with an ephemeral port. The relay copies bytes and does no auth; `crabd` authenticates every relayed connection. The relay reads only `crabd`'s first frame on each connection: until it arrives the connection waits in a 16-place pending queue (oldest evicted, 4 s deadline), and unless it is a success the relay forwards it and closes the connection, so only authenticated connections take one of its 256 slots. The relay sits on its own ICC-off `sandcrab-relay` bridge, never the default one (see [hosting](hosting.md)). |
| TCP | local testing | `crabd serve --tcp 127.0.0.1:5000`. Without `--auth-token-file` it is **unauthenticated** (logged as a warning): bind to loopback or a private network only. |
| vsock | Firecracker | `crabd serve --vsock 1024` (any CID). The host side uses Firecracker's vsock-over-UDS: connect to the VM's vsock Unix socket, write `CONNECT <port>\n`, read one line `OK <host_port>\n`; after that the stream carries frames. Any other reply, or EOF (no guest listener yet), means retry. |
| WebSocket | cloud sandboxes behind a provider's port URL (no host-side connector yet) | `crabd serve --ws 0.0.0.0:7070 --auth-token-file <path>`; it does not start without the token file. HTTP/1.1 upgrade on path `/crabd` only (anything else is `404`), request head at most 8 KiB, 5 s to complete; no subprotocol, no extension, no TLS (the provider's proxy ends it). After the upgrade, **binary messages are chunks of the same byte stream**: message boundaries mean nothing, and the first bytes are the `auth` frame, so the token is never in the URL or a header. The upgrade runs inside the connection's pending place (16, oldest evicted), and a connection that never authenticates is dropped without a closing handshake. A text message closes with 1003, a message over 1 MiB with 1009 (`crabd` sends messages of at most 64 KiB). `crabd` pings every 15 s and closes (1008) after 45 s without any message. There is no half-close: the end of the stream is the close frame (1000), sent after every byte before it, and a tunnel ends on the target's EOF as on vsock. A connection that ends without a close frame was lost. |

`crabd serve` flags: `--default-cwd` (default `/workspace`), `--max-connections` (64),
`--max-inflight` (64), `--max-tunnels` (64), `--max-processes` (64, protocol 0.3),
`--forward-port <p>` (repeatable, protocol 0.3), `--max-forward-conns` (256, protocol 0.3),
`--sync-root <path>` (repeatable, protocol 0.4: the directories `workspace.import` and
`workspace.export` may touch), `--shutdown-grace-ms` (10 000),
`--auth-token-file` (none). On SIGTERM / SIGINT it stops
accepting, lets in-flight requests finish within the grace period, kills background
process groups and removes the Unix socket. Logs go to stderr (`RUST_LOG`, default `info`).

## Tunnels: `tunnel.open` (port forwarding)

microVMs have no Docker-style published ports: Firecracker cannot publish ports, and
libkrun's TSI is disabled because it exposes the host's loopback to the guest. Instead the
host forwards TCP connections to a guest **loopback** port through `crabd`, over the same
transport as tool calls (vsock, vsock-over-UDS, or a Unix socket). The same primitive works
on every backend.

**Wire design: one dedicated connection per tunnel.** The host opens a *new* transport
connection for every forwarded TCP connection. Its first frame is `tunnel.open`; after the
ack the connection leaves frame mode and carries raw bytes in both directions:

```text
-> {"jsonrpc":"2.0","id":1,"method":"tunnel.open","params":{"port":3000}}
<- {"jsonrpc":"2.0","id":1,"result":{"port":3000}}
   ... raw bytes both ways, no more frames, until either side closes ...
```

Multiplexed data frames on the tool connection were rejected: they would add a flow-control
layer to the protocol, let one busy tunnel delay tool responses (head-of-line blocking), and
add per-chunk JSON overhead. vsock and Unix sockets both allow many cheap connections, and
`init.export` already uses the same "ack, then raw bytes" switch.

| | |
| --- | --- |
| Params | `port: u16` (1..=65535). Nothing else: unknown fields such as `host` are `-32602` |
| Target | `127.0.0.1:<port>` inside the guest, then `[::1]:<port>`. Never any other address |
| Result | `{port}`, sent only **after** the guest TCP connect succeeded, so an ack means the stream is live |
| Errors (then `crabd` closes) | `-32602` bad port; `-32004` nothing listening; `-32001` tunnel limit reached or connect failed; `-32002` connect timeout (5 s) |
| Position | must be the **first** frame. Later on a connection it is `-32600` and the connection stays in frame mode |
| Close | EOF on one side is propagated as a half-close (`shutdown(SHUT_WR)`) to the other; the tunnel ends when both directions are done or either side errors. **vsock listeners** (Firecracker, libkrun): when the guest target reaches EOF, `crabd` flushes its bytes and closes the whole tunnel instead (see below) |

It is a connection-level verb, not a tool: it is not in `TOOL_NAMES` and not in `hello`. A
`crabd` that predates it answers `-32601`.

**Limits and safety**

- **Guest:** at most `--max-tunnels` (64) open tunnels; the next `tunnel.open` fails at
  once with `-32001` (no queueing). Tunnel connections give back their
  `--max-connections` slot, so port forwards and tool connections cannot starve each other.
- **Host:** `sandcrab_core::PortForwarder` binds **`127.0.0.1` only** (the address is not
  configurable; port `0` = ephemeral). At most 64 tunnels per forwarder
  (`ForwarderConfig::max_tunnels`); excess TCP connections are accepted and closed at once.
  The connect + `tunnel.open` handshake is bounded (10 s). A refused tunnel closes the host
  client's TCP connection.
- **No amplification:** both relays copy bytes 1:1 with fixed buffers (32 KiB per
  direction in the guest, 64 KiB on the host); nothing is generated or repeated.
- **Teardown:** `PortForwarder::shutdown` (or drop) closes the listener and every open
  tunnel. When `crabd` shuts down (sandbox destroy) it closes all tunnels without waiting for
  the grace period, and the host side sees EOF.
- `tunnel.open` is served on the tools port only, never on the `init.*` control port, and
  runs as the `crabd serve` user.

Host API (`sandcrab-core`): `open_tunnel(&dyn Connector, port, timeout) -> BoxedStream`
for a single stream, and `PortForwarder::bind(connector, guest_port, host_port, config)`
for a listener. Backends wire `SandboxConfig.ports` onto `PortForwards::bind` (one forwarder
per port, `127.0.0.1:<ephemeral>`, reported by `SandboxHandle::published_ports`, closed on
destroy, drop and VMM exit). Docker keeps its own port mapping.

**Half-close over vsock (measured).** Neither microVM vsock bridge preserves half-close in
both directions:

| | host `SHUT_WR` on the vsock UDS | guest `SHUT_WR` |
| --- | --- | --- |
| Firecracker (KVM) | becomes a **full close** (the guest's reply is lost) | **never forwarded** (no EOF on the host) |
| libkrun 1.19.8 (HVF) | **breaks the stream** (reply lost, the host never sees EOF) | forwarded as EOF |

So both backends set `ForwarderConfig::forward_half_close = false`: a client's `SHUT_WR` is
not sent into the tunnel, and the tunnel ends when the guest side closes, the client closes,
or the guest is silent for 30 s after the client's EOF. And on vsock listeners `crabd` closes
the tunnel when its loopback target reaches EOF (after flushing the target's bytes;
`TunnelConfig::close_on_target_eof`), so the host sees the server's FIN on both backends.

What works: HTTP/1.1 (keep-alive or `Connection: close`, with or without `Content-Length`),
HTTP/1.0 (also when the client half-closes after the request), read-until-close clients, and
any protocol framed by length. What does not: protocols that need the guest to see the
client's EOF (upload-until-EOF gets no reply), and a guest server that half-closes first and
then keeps reading (host bytes after the guest's FIN are dropped). Unix-socket transports
(Docker) keep full half-close semantics in both directions.

## Records

Process and forward connections leave frame mode after their ack and carry **records**:

```text
+---------+----------------------+------------------+
| u8 kind | u32 length, big-end. | `length` bytes   |
+---------+----------------------+------------------+
```

| Kind | Connection, direction | Payload | Max length |
| --- | --- | --- | --- |
| `0x01 STDIN` | process, towards the guest | bytes for the program's stdin | 64 KiB |
| `0x02 STDIN_EOF` | process, towards the guest | empty; closes the program's stdin | 0 |
| `0x11 STDOUT` | process, from the guest | stdout bytes (and stderr with `merge`) | 64 KiB |
| `0x12 STDERR` | process, from the guest | stderr bytes, only with `stderr: "stream"` | 64 KiB |
| `0x1F EXIT` | process, from the guest | JSON `ProcessExit`; always the last record, the sender closes after it | 256 KiB |
| `0x21 DATA` | forward, both ways | bytes | 64 KiB |
| `0x22 EOF` | forward, both ways | empty; this side sends no more | 0 |

- `RECORD_HEADER_LEN = 5`. A kind that is unknown, or not valid on that connection and
  direction, or a length above the kind's maximum, is fatal: the receiver closes the
  connection (on a process connection that stops the program's tree). Oversized lengths are
  rejected from the header, before any allocation.
- Payloads are bytes. Nothing treats them as lines or UTF-8; only `EXIT` is JSON.
- The codec (`encode_record`, `encode_record_header`, `parse_record_header`, `RecordDecoder`
  with a `RecordChannel`) is synchronous and runtime-agnostic, like the frame codec.

**Why records and not raw bytes** (as `tunnel.open` uses): stdin needs an end-of-file that
leaves stdout open, and a forwarded upload needs one too. On a raw connection that is a
half-close, which neither microVM vsock bridge carries in both directions (see
[Half-close over vsock](#tunnels-tunnelopen-port-forwarding)). A five-byte header gives an
explicit end-of-file, a tagged stderr and an in-band exit on every transport. It is not
multiplexing: one connection still carries one process or one forwarded connection.

## Processes: `process.open` and `process.cancel`

`process.open` runs one program per dedicated connection, with an exact argv and
environment, and streams its output. It is the programmatic interface; the `bash` and
`process_*` tools stay the LLM interface, unchanged, and do not share process ids with it.

```text
-> {"jsonrpc":"2.0","id":1,"method":"process.open","params":{"process_id":"<uuid>","argv":["make","test"],"env":{"PATH":"/usr/bin:/bin"}}}
<- {"jsonrpc":"2.0","id":1,"result":{"process_id":"<uuid>","pid":42}}
   ... records: STDIN / STDIN_EOF in; STDOUT / STDERR out; EXIT last ...
```

| Param | Type | Default | |
| --- | --- | --- | --- |
| `process_id` | string | required | A UUID chosen by the caller, so a cancel can arrive before the ack |
| `argv` | string[] | required | `argv[0]` is the program (no shell). Not empty; no NUL |
| `env` | map string→string | `{}` | The **exact** environment: nothing is added or inherited. Names not empty, no `=` or NUL |
| `cwd` | string | `default_cwd` | Absolute |
| `stdin` | `"null"` \| `"pipe"` | `"null"` | `pipe`: fed by `STDIN` records, closed by `STDIN_EOF` |
| `stderr` | `"tail"` \| `"merge"` \| `"stream"` | `"tail"` | `tail`: kept for `EXIT` only; `merge`: one pipe with stdout; `stream`: `STDERR` records |
| `stderr_tail_bytes` | u32 | 4096 | Max 65 536. Kept for `EXIT` with `tail` and `stream` |
| `limits` | `{nproc?, data_bytes?, fsize_bytes?, nofile?}` | inherit | `RLIMIT_NPROC`, `RLIMIT_DATA` (at least 32 MiB), `RLIMIT_FSIZE`, `RLIMIT_NOFILE` (at least 64). Above the sandbox's own hard limit → `-32602`, never clamped |
| `oom_score_adj` | u16 | unchanged | 0..=1000; only raises the score |
| `timeout_ms` | u64 | none | Wall-clock bound, timed in the guest; at least 1 |
| `kill_grace_ms` | u64 | 500 | Ask → force grace at the timeout, at the cap and on a closed connection |
| `output_cap` | `{max_bytes, on_overflow: "kill" \| "tail"}` | none | Bounds stdout (and stderr with `merge`). `max_bytes` at least 1; at most 8 MiB with `tail` |

- **The ack means it runs.** `{process_id, pid}` is sent after the program started. Otherwise
  the answer is an error and `crabd` closes the connection: `-32010 SPAWN_FAILED` (could not
  start), `-32011 LIMIT_EXCEEDED` (64 programs open at once, `--max-processes`), `-32012
  CANCELLED` (cancelled before it started), `-32602` (bad params). A connection that closes
  after the request and without `EXIT` means **lost**: the program may have run.
- **Order and backpressure.** Each pipe read becomes one record; nothing reorders within a
  stream. The next read happens only after the previous record was written, so a slow
  receiver blocks the program and memory per stream is one 64 KiB buffer. stdin is the
  mirror image. `EXIT` comes after both output pipes reached EOF.
- **The tree dies with its leader.** When the program exits, whatever it left behind is
  killed, the pipes are drained for at most 2 s, then `EXIT` is sent.
- **Timeout and cap** are enforced in the guest, so they hold when the host is gone. At
  `timeout_ms` the tree is stopped and `EXIT` has `timed_out: true`. With `output_cap`
  `kill`, stdout is cut at `max_bytes`, the tree is stopped and `overflow` is true. With
  `tail`, stdout is not streamed: the last `max_bytes` are sent as `STDOUT` records after the
  program ended, and `overflow` is true when bytes were dropped.
- A closed process connection stops the program: ask, wait `kill_grace_ms`, force.

`EXIT` payload (`ProcessExit`):

| Field | Type | |
| --- | --- | --- |
| `code` | i32 \| null | Exit code; `null` when a signal ended the leader |
| `signal` | i32 \| null | |
| `stderr_tail` | string | Last bytes of stderr, lossy UTF-8, cut at a character boundary. Empty with `merge`. Trimmed further if needed to keep the record within 256 KiB |
| `timed_out`, `cancelled`, `overflow` | bool | |
| `tree_clean` | bool | `false`: something of the tree could not be stopped; destroy the sandbox |
| `duration_ms` | u64 | |

**`process.cancel`** is an ordinary method on a tool connection, so a blocked stdin cannot
hold it up: `{process_id, grace_ms?}` (default 5000; 0 forces at once) →
`{was_running, tree_clean}`. It answers when nothing of the tree is left. It is idempotent;
an unknown or finished id answers `was_running: false`. A cancel that arrives after the
`process.open` frame was read but before the program started is remembered: the program is
not started and the open is answered `-32012`. A cancel for an id `crabd` has not seen yet is
remembered for 60 s (at most 1024 ids, the oldest dropped first), in case the open is still on
its way.

### How `crabd serve` hands a process over

`crabd serve` reads and validates the `process.open` frame, registers the `process_id`, then
starts a short-lived copy of itself, `crabd supervise`, with three descriptors:

| Descriptor | What it is |
| --- | --- |
| stdin | The read end of a **control pipe**. `crabd serve` writes the spec (the request id and the params, env included) as one frame, then keeps the pipe for cancel bytes: `A` (ask) and `F` (force). End-of-file on the pipe stops the tree |
| stdout | The connection itself, a duplicate of the Unix, TCP or vsock socket. `crabd serve` closes its own copy after the start and is not in the data path |
| stderr | Inherited, so the supervisor logs where `crabd serve` logs |

The spec never appears on a command line. The supervisor reads it, marks itself not dumpable,
becomes a child subreaper, applies `limits` and `oom_score_adj` to itself, starts the program
(cleared environment plus exactly `env`, the given argv, its own process group), answers the
open on the connection, pumps records, writes `EXIT` and exits: status 0 when the tree is
clean, 3 when something could not be stopped, 2 on an internal error. `crabd serve` reads
`tree_clean` from that status. `process.cancel` writes `A`, then `F` after the grace.

The tree is every process whose parent chain leads to the supervisor. Ask is `SIGTERM` to the
leader's group and every process of the tree; force is `SIGKILL` to all, reap, list again,
until two listings in a row are empty, for at most 5 s.

**Limit: a program can kill its supervisor.** They run as the same uid. Only the supervisor is
a subreaper; `crabd serve` is not. If the program kills its supervisor, the connection closes
without `EXIT` and whatever the program started keeps running until the sandbox is destroyed.
The host sees a lost process; the TypeScript SDK reports it with `treeClean: false`. Destroy
the sandbox before running anything else in it.

## Forwards: `forward.listen`, `forward.accept`, `forward.stats`

A forward makes a loopback port inside the sandbox reach a target the **host** chose. The
sandbox keeps network `disabled`, and every connection is still opened by the host.

```text
program in the sandbox ── connect 127.0.0.1:P ──► crabd
listen connection:  -> {"jsonrpc":"2.0","id":1,"method":"forward.listen","params":{}}
                    <- {"jsonrpc":"2.0","id":1,"result":{"ports":[P]}}
                    <- {"jsonrpc":"2.0","method":"forward.incoming","params":{"conn_id":7,"port":P}}
new connection:     -> {"jsonrpc":"2.0","id":1,"method":"forward.accept","params":{"conn_id":7}}
                    <- {"jsonrpc":"2.0","id":1,"result":{"port":P}}
                       ... DATA / EOF records both ways until either side closes ...
```

| Method | Kind | Params | Result |
| --- | --- | --- | --- |
| `forward.listen` | connection-level | `{}` | `{ports: u16[]}`; the connection stays in frame mode and receives `forward.incoming` notifications. One at a time; a second is `-32001` |
| `forward.incoming` | notification, from `crabd` | `{conn_id: u64, port}` | none |
| `forward.reject` | notification, from the host, on the listen connection | `{conn_id}` | none; the target could not be reached |
| `forward.accept` | connection-level | `{conn_id}` | `{port}`, then `DATA` / `EOF` records. A `conn_id` is used once; unknown is `-32004` |
| `forward.stats` | method on a tool connection | `{}` | `[{port, accepted, refused: {no_listener, cap, unclaimed, rejected}}]`, counters since start |

- **Fixed ports, set at spawn**: `crabd serve --forward-port <p>` (repeatable) or
  `init.configure` `forward_ports`. `crabd` binds `127.0.0.1:<p>` (and `[::1]:<p>`) before
  it answers `hello`; a port that cannot be bound fails the start.
- **Fail closed.** No listen connection, over a cap, not accepted within 10 s, or rejected:
  the program's connection is closed and the matching counter goes up. A port not in the
  list gets `ECONNREFUSED` from the kernel.
- **Limits:** 16 forwards per sandbox; 64 connections per forward; 256 per sandbox
  (`--max-forward-conns`); 32 announced and not yet accepted. Forward connections do not take
  `--max-connections` slots. The per-forward 64 is fixed in `crabd`; a host that wants fewer
  rejects the excess itself (they count as `rejected`). A connection counts against the caps
  from its announcement until its relay ends.
- `EOF` gives a correct half-close in both directions on every transport, so upload-until-EOF
  works (unlike a raw `tunnel.open` over vsock). An `EOF` record becomes `shutdown(SHUT_WR)`
  towards the program. The relay ends when both directions have ended (then `crabd` closes the
  host connection), when the program's side fails, or when the host connection drops without an
  `EOF` record (then the program's connection is closed). Buffers: 32 KiB per direction in
  `crabd`.

Rules for the ids and the listen connection:

| Rule | |
| --- | --- |
| `conn_id` | A `u64` counter that starts at 1 for each `crabd`. Each id is accepted once; an unknown or used id is `-32004` and the connection is closed |
| Deadline | An announced connection not accepted within 10 s is closed (`unclaimed`) |
| A dropped listen connection | Connections already announced stay acceptable until their deadline, so a host that reconnects can still take them. New connections are refused (`no_listener`) until a listen connection is back |
| A second `forward.listen` | Refused with `-32001` and closed while the first is alive |
| `forward.reject {conn_id}` | Closes the program's connection. An unknown id is ignored |

## `fs.identity`

A method on a tool connection, not an LLM tool: `{paths: string[]}` (absolute, not empty) →
`[{dev, ino}]`, one per path in order, as `stat` reports them. The host uses it to check that
a bind-mounted folder is the one it resolved (`(dev, ino)` match).

## Workspace sync: `workspace.import` and `workspace.export`

Protocol 0.4. Two connection-level verbs that copy one directory tree into or out of a
sandbox as a [`sandcrab-tar-v1`](#archive-format-sandcrab-tar-v1) archive. They serve
backends that cannot share a host directory with the guest. Like `process.open`, each runs on
its own fresh connection (after [`auth`](#authentication-auth) where a token is set), is not
in `TOOL_NAMES`, not in `hello.tools` and not part of `Call`. Types and constants:
`sandcrab_protocol::sync`. Check for `"workspace.sync"` in `hello.features` first; a `crabd`
without it answers `-32601`.

```text
import (host to guest)
-> {"jsonrpc":"2.0","id":1,"method":"workspace.import","params":{"guest_path":"/workspace","mode":"rw"}}
<- {"jsonrpc":"2.0","id":1,"result":{"format":"sandcrab-tar-v1"}}
-> chunk, chunk, ..., end chunk
<- {"jsonrpc":"2.0","id":1,"result":{"entries":12,"bytes":3456}}      (or an error)

export (guest to host)
-> {"jsonrpc":"2.0","id":1,"method":"workspace.export","params":{"guest_path":"/workspace","ignore":["node_modules/"]}}
<- {"jsonrpc":"2.0","id":1,"result":{"format":"sandcrab-tar-v1","entries":12,"bytes":3456}}
<- chunk, chunk, ..., end chunk
<- {"jsonrpc":"2.0","id":1,"result":{"entries":12,"bytes":3456}}
```

| Verb | Params | Ack (`result` of the first response) | Final frame (`result`) |
| --- | --- | --- | --- |
| `workspace.import` | `WorkspaceImportParams`: `guest_path`, `mode?`, `owner?`, `compression?`, `limits?` | `WorkspaceImportAck`: `{format}`. The guest is ready for chunks | `WorkspaceImportDone`: `{entries, bytes}`, what was unpacked |
| `workspace.export` | `WorkspaceExportParams`: `guest_path`, `ignore?`, `compression?`, `limits?` | `WorkspaceExportAck`: `{format, entries, bytes}`, the counts of a stat-only pre-check; sent only when the tree fits the limits | `WorkspaceExportDone`: `{entries, bytes}`, what was packed |

| Field | Type | Default | Meaning |
| --- | --- | --- | --- |
| `guest_path` | string | required | Absolute, no NUL, no `.` or `..` component, not `/`. It must be a sync root the daemon was started with (`crabd serve --sync-root`), or lie beneath one; no component beneath the root may be a symlink. For an import it must be absent (it is then created) or an empty directory; for an export it must be a directory |
| `mode` | `"rw"` or `"ro"` | `"rw"` | Import only. `ro` marks a tree the backend seals read-only after the import, in a separate privileged step; the import itself writes the tree either way |
| `owner` | `{uid, gid}` | the daemon's user | Import only. Numeric owner of everything created, the target included. Another user than the daemon's needs a daemon that may `chown` (root); otherwise the import fails and is undone |
| `compression` | `"none"` or `"gzip"` | `"none"` | How the chunks carry the archive: the tar stream as is, or one gzip stream of it |
| `ignore` | string[] | `[]` | Export only. Glob patterns matched against the path relative to `guest_path`; a trailing `/` means the directory and everything in it. At most 256 patterns of at most 1024 bytes (`sync::MAX_IGNORE_PATTERNS`, `sync::MAX_IGNORE_PATTERN_LEN`), relative (no leading `/`) |
| `limits` | `{max_bytes?, max_entries?, max_file_bytes?}` | 2 GiB, 200 000, 1 GiB | Bounds on the uncompressed tree: bytes of file content, entries, bytes of one file. Each at least 1. The sender checks them before the first byte and the receiver checks them again |

Unknown params fields are rejected (`-32602`); acks and final frames accept unknown fields.
`format` is always `"sandcrab-tar-v1"`. `bytes` counts file content, uncompressed.

**Chunks.** After the ack the archive travels as chunks, not frames: a `u32` big-endian
length, then that many bytes, at most 256 KiB (`sync::MAX_CHUNK_LEN`). Length 0 ends the
archive (`sync::END_CHUNK`); the end is in the stream because a WebSocket transport has no
half-close. Chunk boundaries mean nothing. A header over the limit is a protocol error: the
receiver fails the sync and closes the connection (`crabd` sends its error final frame
first). `sandcrab-archive` re-exports these constants and functions; there is one definition.

**Final frame.** One ordinary [frame](#framing) after the end chunk: a second response to
the `id` of the opening request, carrying a `result` or an `error`. The connection carries
nothing after it; `crabd` closes it. On an import the guest may send an error final frame
before the end chunk (it refused the archive): the host must be ready to read a frame while
it still sends, and stops sending. `crabd` then reads and drops what still arrives for up to
2 s, so the frame is not lost to a reset, and closes.

**Failure.** A sender that fails mid-way closes the connection. A receiver treats a missing
end chunk or a missing final frame as a failed sync, whatever arrived before. Nothing is
resumed: a new sync starts on a new connection. So an export whose packing fails after the
ack ends without a final frame, and an import whose connection ends, or carries no byte for
120 s, is dropped without one.

**What `crabd` guarantees.**

- An import goes through `sandcrab_archive::unpack_safe` only (the rules of
  [`sandcrab-tar-v1`](#archive-format-sandcrab-tar-v1) consumers), then checks the gzip
  trailer and the end chunk. Modes are kept as sent (permission bits only); setuid and setgid
  bits reject the archive.
- A refused or interrupted import leaves the target as it was: emptied, and removed when the
  import created it. It can be tried again.
- An export packs what the stat-only pre-check counted: ignored paths, sockets, FIFOs,
  devices and other filesystems are in neither. Symlinks are stored, never followed.
- At most 8 sync connections at once; they do not count against `--max-connections`. Two
  syncs never overlap on a path: a second one of the same directory, of one above it or of
  one beneath it is refused while the first runs.
- `mode: "ro"` changes nothing in the import. The backend seals the tree afterwards with
  [`crabd seal`](#crabd-prepare-and-crabd-seal).

**Errors.** Before the ack, one error frame and the connection closes:

| Code | When |
| --- | --- |
| `-32602 INVALID_PARAMS` | Bad or unknown params, a bad `ignore` pattern |
| `-32003 PATH_NOT_ALLOWED` | `guest_path` is not at or beneath a sync root, or passes through a symlink |
| `-32004 NOT_FOUND` | Export: `guest_path` does not exist |
| `-32006 TOO_LARGE` (`{size, limit}`) | Export: the tree, or its largest file, is over a byte limit |
| `-32011 LIMIT_EXCEEDED` (`{what, limit}`) | Export: more entries than `max_entries` (`what: "entries"`). Either verb: too many syncs at once (`what: "syncs"`) |
| `-32001 EXECUTION_FAILED` | Import: the target is not empty or not a directory. Either verb: a sync of an overlapping path is in progress, an I/O error |
| `-32600 INVALID_REQUEST` | The verb was not the first frame of its connection |

After the ack of an import, the final frame is `-32001 EXECUTION_FAILED` for every refused
archive: a rule of the unpacker, a limit (the receiver's check has no structured code), a
bad chunk header, a gzip error, data after the archive, or an owner that cannot be set.

## `crabd prepare` and `crabd seal`

Two commands of the `crabd` binary, not frames. A backend whose provider starts no program of
ours (a cloud sandbox) runs them through the provider's exec API, as root. They are the only
programs it runs that way.

`crabd prepare --config <file>` reads a `PrepareConfig` (JSON, `sandcrab_protocol::prepare`):

| Field | Meaning |
| --- | --- |
| `user?` | `{uid, gid, home?, name?}`: who `crabd serve` and every tool process run as. Default: the caller of `sudo` (`SUDO_UID`, `SUDO_GID`), else the user `prepare` runs as |
| `listen` | `<ip>:<port>` for `crabd serve --ws` |
| `auth_token_file` | The token file. Given to the user with mode `0600`; `serve` deletes it after reading |
| `default_cwd` | `--default-cwd`; created for the user when missing |
| `sync_roots?` | One `--sync-root` each. Created owned by the user; one that exists must be an empty directory |
| `env?` | Environment of `serve` and the tools, over `PATH`, `HOME`, `USER`, `LOGNAME`. Nothing of the caller's environment is kept |
| `log_file?` | Log of `serve`. Default `/tmp/crabd-serve.log`, mode `0600` |

It starts `crabd serve` in its own session and with `/` as its working directory, waits
until the listener is bound (at most 10 s), prints `{"serve_pid", "uid", "gid"}` on stdout
and exits 0. Any failure exits 1 with the reason
on stderr, including the end of the log when `serve` did not come up.

`crabd seal <path>...` makes each directory read-only for every user: a bind mount over
itself, remounted `ro,nosuid,nodev` (and `noexec` where it already was). A write then fails
with `EROFS`. The backend runs it after the import of a read-only mount and before the first
tool call. Undoing it needs `CAP_SYS_ADMIN`. Linux only.

A bind mount covers a path, not the directory beneath it, so two things keep the seal whole:

- No process of the sandbox user holds the directory from before the seal. The only such
  process is `crabd serve`: it runs in `/`, not in `default_cwd` (which may be the sealed
  directory or lie in it), and keeps no descriptor of a sync root after an import. Tools and
  programs get their working directory per call, after the seal.
- `seal` exits 1 for a directory with an ancestor, above its parent, that the directory's
  owner may rename (a writable, non-sticky grandparent, for example a read-only mount two
  levels into a read-write one): renaming it would move the sealed mount away and leave room
  for a writable directory at the old path. The mount point itself cannot be renamed or
  removed, so a read-only mount directly inside a read-write one is fine.

## `init.*` control contract (microVMs)

In a Firecracker VM, `crabd` is PID 1 (`crabd init`, also selected automatically when its
PID is 1). It serves a separate **control port** (vsock port `1`, `CONTROL_PORT`) that is
never exposed to agents. The tools port defaults to `1024` (`DEFAULT_TOOLS_PORT`). Same
framing and envelope as tool calls; `ping` is also answered on the control port as a
readiness probe.

| Method | Params | Result |
| --- | --- | --- |
| `init.configure` | `InitConfig`: `sandbox_id`, `hostname`, `user {uid, gid, home?, name?}`, `env`, `default_cwd`, `mounts[]` (see below), `network`, `dns[]`, `tools_port`, `host_time_unix_ms?`; since 0.3 `tmp_exec?`, `tmp_size_mb?`, `pids_max?`, `nofile?`, `forward_ports?` (below) | `{serve_pid, boot_ms}`; once per boot |
| `init.export` | `{drive_id}` (a writable drive) | `{format: "sandcrab-tar-v1", guest_path}`, then **raw tar bytes until EOF** on the same connection |
| `init.shutdown` | `{grace_ms}` (default 500) | `{}`; then processes get SIGTERM, SIGKILL after the grace, and the guest reboots so the VMM exits |

Configuration travels over vsock rather than the kernel command line because `env` may
carry secrets and `/proc/cmdline` is world-readable. Drive ids are at most 20 bytes (the
virtio-blk serial limit); ext4 labels at most 16. After an `init.export` ack the
connection carries no more frames; open a new control connection for further requests.

The 0.3 fields are all optional and are not serialized at their defaults, so a config
without them parses as before and stays byte-compatible with older guests:

| Field | Default | Effect |
| --- | --- | --- |
| `tmp_exec` | `false` | Drop `noexec` from the `/tmp` tmpfs (`nosuid,nodev` stay) |
| `tmp_size_mb` | 256 (`SANDBOX_TMP_SIZE_MB`) | Size of the `/tmp` tmpfs; counts against the sandbox's memory |
| `pids_max` | 1024 (`SANDBOX_PIDS_MAX`) | `pids.max` of the sandbox cgroup |
| `nofile` | inherited | `RLIMIT_NOFILE` of `crabd serve` and every tool process |
| `forward_ports` | `[]` | Passed to `crabd serve` as `--forward-port` |

Each `mounts[]` entry (`GuestMount`) is a flat object with a `source` discriminator:

| `source` | Fields | Used by |
| --- | --- | --- |
| `"block"` (default when absent) | `drive_id`, `label?`, `guest_path`, `read_only?` | Firecracker workspace drives, libkrun block volumes |
| `"virtio_fs"` | `tag` (at most 36 bytes), `guest_path`, `read_only?` | libkrun host-dir workspaces (`mount -t virtiofs <tag>`) |

Fields of the other kind are rejected. Hosts serialize block mounts **without** `source`,
so configs stay byte-compatible with guests that predate it; configs without `source`
parse as block.

Full design: [design/firecracker-backend.md](design/firecracker-backend.md).

## Archive format `sandcrab-tar-v1`

Used to copy a workspace out of a guest (`init.export`), by
[`workspace.import` and `workspace.export`](#workspace-sync-workspaceimport-and-workspaceexport), and by any
backend that moves a workspace in or out. A POSIX/GNU tar stream (GNU long-name / long-link allowed) with the
standard end-of-archive marker.

Producers (`crabd`):

- entry paths relative to the workspace root, `/`-separated, never absolute, no `..` or
  `.`; the root itself is not an entry;
- only directories, regular files and symlinks (stored, never followed); sockets, FIFOs and
  devices are skipped; hard links become independent files;
- a directory before its contents, siblings in byte order (deterministic);
- permission bits kept (`0o777` for files and symlinks, `0o1777` for directories), setuid /
  setgid dropped; mtime kept; uid/gid informational only;
- one filesystem only (nested mounts skipped); `lost+found` at the root is skipped.

Consumers (`sandcrab_archive::unpack_safe`, on the host and in `crabd`) reject absolute or `..` paths, hard
links, devices / FIFOs, setuid / setgid bits, writes through a symlink, duplicate entries,
a missing end-of-archive marker, and archives over the size or entry limits.

## Server API (client ↔ `sandcrab server`)

`sandcrab server` owns one backend and serves clients on a Unix stream socket. This is the
protocol between a client (the TypeScript SDK in `sdk/typescript`) and the server. Operator
guide: [server.md](server.md); for a server on the cloud backend also
[cloud-vercel.md](cloud-vercel.md); what 1.1 means for the SDK: [sdk-typescript.md](sdk-typescript.md). Design and reasons:
[design/server-and-sdk.md](design/server-and-sdk.md) §5.

Source of truth: [`crates/sandcrab-protocol/src/api.rs`](../crates/sandcrab-protocol/src/api.rs).
`server_api_schema()` exports one JSON Schema document for the whole API, pinned by the snapshot
[`crates/sandcrab-protocol/tests/snapshots/server-api.schema.json`](../crates/sandcrab-protocol/tests/snapshots/server-api.schema.json)
and copied byte for byte to `sdk/typescript/schema/`, from which the SDK generates its types. Its
`methods` table names each method's kind (`control` or `connection`), params and result; it also
has `notifications`, `errors` and `records` tables.

API version **`1.1`** (`API_VERSION`). Features: `forwards`, `mounts`, `selftest`, `sync`.

**1.1 only adds to 1.0** (design: [design/cloud-backend-vercel.md](design/cloud-backend-vercel.md) §3.6).
A 1.1 server serves 1.0 clients, and every new field may be absent, which means what 1.0 did:

| Added in 1.1 | Absent means |
| --- | --- |
| `delivery` and `ignore` on a mount of `sandbox.create` | `delivery: "live"`, nothing ignored |
| Method `sandbox.sync` | |
| `sync` on `sandbox.destroy` | `"required"` |
| `mounts_live`, `mounts_synced` in `server.capabilities` | A 1.0 server: read `supports_host_dir_mounts` as `mounts_live`, and no synced mounts |
| Feature `sync` in `server.hello` | No synced mounts, no `sandbox.sync`, no `sync` on destroy |
| Error codes `SYNC_FAILED` (-32109) and `CONNECTION_LOST` (-32110) | |
| `mounts_lost` on `sandbox.destroyed` | Nothing lost |
| `backend` may be `vercel` | |

A 1.0 server rejects fields it does not know, so a client sends `delivery`, `ignore`, `sync` and
`sandbox.sync` only to a server whose `features` name `sync`. The types leave each of them off the
wire at its default, so a 1.1 request that asks for nothing new is the 1.0 request, byte for byte.

Every 1.1 server names the feature `sync`, on any backend: it means the server knows the fields
above. Whether a synced mount is delivered is the backend's: `mounts_synced` in
`server.capabilities` (today `true` on `vercel` only, where `mounts_live` is `false`). On a
backend with live mounts a `synced` mount is `POLICY_UNENFORCEABLE`, `sandbox.sync` answers
`{mounts: []}` and `sync` on a destroy changes nothing.

### Wire

- The same frames as `crabd`: a u32 big-endian length, then one JSON-RPC 2.0 object, at most
  16 MiB ([Framing](#framing)).
- Params reject unknown fields (`-32602`). Results and notifications accept them, so an older
  client keeps working against a newer server. Optional params may be absent or `null`; nullable
  result fields are always present.
- No TCP listener and no token. Who may connect is decided by the peer's uid (below).

### Connections and the first frame

The server reads the peer's credentials (`SO_PEERCRED` on Linux, `getpeereid` on macOS) before
it reads anything. A uid that is not in the server's allow list gets one `-32008 UNAUTHORIZED`
frame with `id: null` and `data: {}`, then the connection closes. The server half-closes and
drains what the client is still writing, so the client can read the answer instead of failing on
`EPIPE`. Over the connection cap the client gets one `-32104 LIMIT_EXCEEDED {what:
"connections", limit}` frame, the same way.

Every admitted connection then sends one first frame within 2 s (or it is closed). Its method
decides the kind of connection:

| First frame | Kind | After the answer |
| --- | --- | --- |
| `server.hello` | control | Requests, responses and notifications, in frames. At most 64 requests in flight per connection; beyond that the server stops reading |
| `process.spawn` | one process | [Records](#records): `STDIN` / `STDIN_EOF` in, `STDOUT` / `STDERR` / `EXIT` out |
| `forward.attach` | one forwarded connection | Raw bytes both ways |

Any other first method is `-32600`, then close.

**Ownership.** A sandbox belongs to the peer uid that created it. For another uid it does not
exist: `SANDBOX_NOT_FOUND` on every method that names it, absent from lists, `destroyed: false`
on destroy, a cancel finds nothing, an attach is `-32004`. Clients of the same uid share their
sandboxes.

### `server.hello`

| Params | Result |
| --- | --- |
| `client: string` (free form), `api_version: "major.minor"` | `server_version`, `api_version`, `features: string[]`, `backend` (`docker`, `libkrun`, `firecracker` or `vercel`), `limits` |

`limits`: `max_connections`, `max_requests_in_flight`, `max_sandboxes`,
`max_processes_per_sandbox`, `max_mounts`, `max_vcpu`, `max_memory_mb`, `max_pids`,
`max_nofile`, `default_ttl_secs`, `max_ttl_secs`. `max_connections` is the cap in force (it
depends on the server's fd limit). `max_mounts` is the backend's real room: 4 on libkrun x86_64,
16 elsewhere. `max_disk_mb` is not advertised.

**Versions.** A server at `M.N` serves clients of major `M` and minor `N - 1` or later. Another
major, an older minor or a malformed version is `-32009 UNSUPPORTED_VERSION {server, client}`,
then close. So a 1.1 server serves clients at 1.0 and later, and a 1.0 server serves a 1.1 client
(which then uses only what `features` names). A stopping server answers `SHUTTING_DOWN`. The TypeScript SDK also refuses a server
older than its own minimum and checks `features` before it uses mounts, forwards or the
self-test, and `sync` before it sends a synced mount, `sandbox.sync` or `sync` on a destroy.

A second `server.hello` on a control connection is `-32600`.

### Methods on a control connection

| Method | Params | Result | Notes |
| --- | --- | --- | --- |
| `server.capabilities` | `template?` | `backend`, `hardware_isolated`, `multi_tenant_safe`, `supports_host_dir_mounts`, `mounts_live`, `mounts_synced`, `supports_forwards`, `tree_kill` (`subreaper` \| `process_group`), `nproc_scope` (`host_uid` \| `sandbox`), `mount_identity_checked`, `max_mounts`, `selftest` | `selftest` is `{template, ok, reason, age_secs}` for the last self-test of that template **as the caller's uid:gid**, or `null`: no template named, or never run for this user. Read `null` as "isolation not proven". `tree_kill` says `subreaper` unless a live sandbox reported the fallback. `supports_host_dir_mounts`: `mounts` are served at all. `mounts_live` and `mounts_synced` (1.1) say which `delivery` is |
| `server.selftest` | `template`, `max_age_secs?` | `SelftestReport`: `ok`, `reason`, `backend`, `template`, `started_at`, `duration_ms`, `lines[]` of `{id, status: pass \| fail \| inconclusive, required, detail, evidence}` | Runs as the caller's uid:gid. Returns the last report for that template and user when it is younger than `max_age_secs`; otherwise runs one (one at a time per template, at most 180 s). A run that cannot start is `ok: false` with no lines and a reason that starts "isolation not proven". An empty `template` means the server's `default_template` |
| `sandbox.create` | `SandboxCreate` (below) | `SandboxInfo` | The creating connection serves the sandbox's forwards |
| `sandbox.get` | `sandbox_id` | `SandboxInfo` | With fresh forward counters from the guest |
| `sandbox.list` | `labels?` (all must match), `created_after?`, `created_before?` (RFC 3339) | `SandboxInfo[]` | The caller's sandboxes only. Forward counters are zero here; use `sandbox.get` |
| `sandbox.set_ttl` | `sandbox_id`, `ttl_secs: u64 \| null` (required; `null`: no TTL) | `SandboxInfo` | 0 is `-32602`; above `max_ttl_secs` is `LIMIT_EXCEEDED`. On `vercel`, `null` is `POLICY_UNENFORCEABLE` (a provider session is never unbounded) and a longer TTL extends the provider session first |
| `sandbox.destroy` | `sandbox_id`, `sync?: "required" \| "skip"` (1.1; default `required`) | `{destroyed}` | `false`: already gone, or not the caller's. `required` copies the read-write synced mounts back first; when that fails the answer is `SYNC_FAILED` and **the sandbox stays** until its TTL, because it holds the only copy. `skip` destroys without copying back. Without synced mounts `sync` changes nothing |
| `sandbox.sync` (1.1) | `sandbox_id`, `paths?: string[]` (mount paths; absent: every read-write synced mount), `on_conflict?: "refuse" \| "overwrite"` (default `refuse`) | `{mounts: [{path, files, entries, bytes, status: "synced" \| "conflict" \| "failed", error}]}` | Copies synced mounts back to the host while the sandbox runs. One entry per mount, in mount order; mounts are independent, so one that failed does not undo another. `conflict`: the host folder changed since it was copied in, and nothing was written (`overwrite` forces it). `failed`: nothing was written, try again. `error` is `null` when `synced`. `path` is the mount's `path` as `SandboxInfo.mounts` shows it. One sync per sandbox at a time: a second is `CONFLICT` (also while a destroy copies back). A `paths` entry that is not a read-write synced mount of this sandbox (unknown, a `ro` mount, a live mount, not absolute) is `-32602`, and nothing is copied. A sandbox without synced mounts answers `{mounts: []}` |
| `sandbox.destroy_by_label` | `labels` (not empty) | `{matched, destroyed, remaining: string[], empty}` | Within the caller's sandboxes: destroy every match, then look again. `empty` only when every destroy succeeded and the second look finds none |
| `process.cancel` | `process_id`, `grace_ms?` (default 5000; 0 forces) | `{was_running, tree_clean}` | Answers when the tree is gone. A cancel for an id not yet open is remembered (60 s, at most 1024), and that spawn is answered `CANCELLED` |
| `forward.serve` | `sandbox_id` | `{ports}` | This connection now serves the sandbox's forwards (after a reconnect or a client restart) |
| `forward.reject` | `conn_id`, `reason?` | `{}` | The client could not reach its target; the guest closes the program's connection |

`SandboxCreate`:

| Field | Default | |
| --- | --- | --- |
| `template` | required | Empty: the server's `default_template` |
| `labels` | `{}` | At most 16. Key `[a-z0-9][a-z0-9._-]{0,62}`, not starting with `sandcrab.`; value at most 256 bytes |
| `ttl_secs` | the server's `default_ttl_secs` | Absent: the default. `null`: no TTL (`POLICY_UNENFORCEABLE` on `vercel`). At most `max_ttl_secs`, which on `vercel` is capped by the provider's session limit |
| `mounts` | `[]` | `{path, mode: "ro" \| "rw", delivery?, ignore?}`. At most `max_mounts`, none nested in another. `path` is absolute, resolved and the same on the host and in the sandbox; it must lie under an allowed root and contain no symlink. `delivery` (1.1): `"live"` (the default: shared with the sandbox) or `"synced"` (copied in at create, copied back by `sandbox.sync` and at destroy; a `ro` mount is never copied back). `live` on a backend without live mounts, or `synced` on one without sync, is `POLICY_UNENFORCEABLE`: the server never picks the other one. `ignore` (1.1, only with `synced`): glob patterns relative to the mount root, copied neither in nor back; a trailing `/` means the directory and everything in it |
| `network` | `"disabled"` | Or `"unrestricted"` |
| `forwards` | `[]` | `{guest_port, max_connections?}`, at most 16. `max_connections` defaults to 64 |
| `user` | the peer's uid:gid | `"uid:gid"`. Another uid or gid needs the server's `allow_sandbox_uids` / `allow_sandbox_gids`; uid or gid 0 needs `allow_root_user`. Refusal: `POLICY_UNENFORCEABLE`. On a backend that only syncs (`mounts_live: false`) the default is the backend's own sandbox user, not the peer's, and only the rule for 0 applies: no host file is written as the sandbox user |
| `resources` | the template's | `vcpu`, `memory_mb`, `disk_mb`, `pids_max`, `nofile`. Above a server limit: `LIMIT_EXCEEDED {what, limit}`; `vcpu` and `memory_mb` are checked with the template's values filled in |
| `tmp_exec` | `false` | Drop `noexec` from `/tmp` |
| `tmp_size_mb` | 256 | Size of `/tmp` (counts against the sandbox's memory) |

`SandboxInfo`: `sandbox_id` (a UUID), `template`, `labels`, `state` (`running` \|
`destroying`), `created_at`, `expires_at` (RFC 3339 or `null`), `backend`, `mounts` (as
created; `delivery` and `ignore` appear only on a synced mount),
`forwards[]` of `{guest_port, accepted, refused: {no_listener, cap, unclaimed, rejected}}`,
`forwards_served`.

### Process connections: `process.spawn`

```text
client -- new connection --> {"jsonrpc":"2.0","id":1,"method":"process.spawn","params":{"sandbox_id":"...","process_id":"<uuid>","argv":[...],"env":{...}}}
client <-- {"jsonrpc":"2.0","id":1,"result":{"process_id":"<uuid>"}}      the program runs
client --> STDIN records ... STDIN_EOF
client <-- STDOUT / STDERR records ... EXIT                              then the server closes
```

Params: `sandbox_id`, then the fields of [`process.open`](#processes-processopen-and-processcancel)
at the same level (unknown fields rejected). The server checks the params and the owner,
registers the `process_id`, opens `process.open` in the guest with the same id and values, and
answers after the guest's ack. No pid leaves the server. It relays records unchanged, checking
only each record's kind and length, and holds at most one record per direction: a client that
does not read stops the program, and a program that does not read stdin stops the client's
writes.

| What happened | The client gets |
| --- | --- |
| Bad params, not the owner, a `process_id` in use by a live process, 64 processes already open in the sandbox, the server stopping | One error frame, then close: `-32602`, `SANDBOX_NOT_FOUND`, `CONFLICT`, `LIMIT_EXCEEDED`, `SHUTTING_DOWN` |
| A cancel came before the guest open was written | `-32012 CANCELLED`; nothing ran |
| Nothing could be sent to the guest | `UNAVAILABLE`; nothing ran |
| The guest refused | `crabd`'s error unchanged: `SPAWN_FAILED {errno, what}`, its `-32011 LIMIT_EXCEEDED`, `CANCELLED`, `-32602` |
| The guest connection ended after the request and before the ack, or before `EXIT` | The connection closes without an answer, or without `EXIT`: **lost**. The program may have run |
| The program ran | The ack, records, `EXIT` last, then close |

A process lives as long as its connection. A client that closes it stops the tree (ask,
`kill_grace_ms`, force). A lost control connection stops nothing.

### Forwards to the client

A sandbox's forwards are served by one control connection of its owner: the one that created
it, or the last that called `forward.serve`.

```text
server --> forward.incoming {conn_id, sandbox_id, guest_port}        on the serving control connection
client     connects its own target (a loopback port, a Unix socket, an in-process handler)
client -- new connection --> {"method":"forward.attach","params":{"conn_id":"..."}}
client <-- {"result":{}}                                              then raw bytes both ways
   or
client --> forward.reject {conn_id, reason?}                         on the control connection
```

| Rule | |
| --- | --- |
| `conn_id` | 128 random bits, hex. Used once |
| Deadline | The server waits 9 s for the attach (the guest's own deadline is 10 s). No serving connection, a lost one, a timeout or a reject: the guest closes the program's connection |
| Who may attach | Only a connection of the same uid as the announcement. Otherwise, and for an unknown or used id: `-32004`, then close |
| Half-close | A half-close on the attach socket is an end-of-file towards the program |
| Cap | Forwarded connections are capped server-wide (4096, less on a low fd limit); one past the cap is rejected |

The server never connects to anything on a client's say-so.

### Notifications

| Notification | Params | Sent |
| --- | --- | --- |
| `forward.incoming` | `{conn_id, sandbox_id, guest_port}` | On the control connection that serves the sandbox's forwards |
| `sandbox.destroyed` | `{sandbox_id, reason: "destroyed" \| "ttl" \| "backend_exit", mounts_lost?: [{path}]}` | To every control connection of the owner uid, after `sandbox.destroy`, `sandbox.destroy_by_label` (`destroyed`) and a TTL expiry (`ttl`, noticed within about a second). `backend_exit`: the backend no longer runs the sandbox and the server removed it. It is sent on `vercel` only (the provider ended or stopped the session), when a call into the sandbox finds out: a `sandbox.destroy` (which then answers `{destroyed: true}`), a `process.cancel`, or the server's own check of a sandbox whose connection is down, so it can come a minute after the fact. On Docker and libkrun it is never sent: a sandbox whose container or VM died stays listed until it is destroyed. A race can send one twice. `mounts_lost` (1.1): the read-write synced mounts whose changes went with the sandbox (`ttl`: the copy back at the expiry failed; `backend_exit`: nothing was left to copy from), each by the mount's `path`; the host folder is intact and as old as the last sync. Absent: nothing lost |
| `server.shutdown` | `{grace_ms}` (5000) | To every control connection, when the server starts to stop. Then processes are cancelled with that grace and every sandbox is destroyed |

### Error codes

`crabd`'s codes ([Errors](#errors)) pass through unchanged for `process.spawn` and
`process.cancel`. The server adds:

| Code | Name | Meaning | `data` |
| --- | --- | --- | --- |
| -32101 | `UNAVAILABLE` | The backend could not start or reach the sandbox. Nothing ran; trying again may work | `{detail}` |
| -32102 | `SANDBOX_NOT_FOUND` | No such sandbox (or not the caller's) | `{sandbox_id}` |
| -32103 | `MOUNT_NOT_ALLOWED` | Outside the allowed roots, nested, through a symlink, over the cap, touching the server's own directories, or (libkrun) over a guest system directory | `{path, reason, cap?}` |
| -32104 | `LIMIT_EXCEEDED` | A server limit: sandboxes, processes, connections, a resource, `ttl_secs` | `{what, limit}` |
| -32105 | `POLICY_UNENFORCEABLE` | The backend cannot enforce what was asked (forwards on Firecracker or vercel, a live mount or no TTL on vercel, a synced mount on a backend with live mounts), or a sandbox user the config does not allow | `{detail}` |
| -32106 | `TEMPLATE_ERROR` | Template not found, unpinned, or its pin does not match | `{kind: not_found \| unpinned \| pin_mismatch, template}` |
| -32107 | `SHUTTING_DOWN` | The server is stopping | `{}` |
| -32108 | `CONFLICT` | A `process_id` in use by a live process; a `sandbox.sync` while another runs for that sandbox | `{detail}` |
| -32109 | `SYNC_FAILED` | (1.1) A synced mount could not be copied in (the create fails, nothing is left) or back (`sandbox.destroy`: the sandbox stays). The host folder is untouched | `{detail}` |
| -32110 | `CONNECTION_LOST` | (1.1) The server's connection to the sandbox dropped while the call was in flight. **The call may have run**; the server did not send it again. Unlike `UNAVAILABLE`, do not retry blindly | `{detail, may_have_run: true}` |
| -32009 | `UNSUPPORTED_VERSION` | `server.hello` with an `api_version` the server does not serve | `{server, client}` |
| -32008 | `UNAUTHORIZED` | The peer's uid is not allowed. One frame (`id: null`), then close | `{}` |

There is no `SYNC_CONFLICT` code. A mount whose host folder changed is the status `conflict` of
that mount in the `sandbox.sync` result, and a second sync at once is `CONFLICT`.

Where the two 1.1 codes come from, as the server is built:

| Code | Answers |
| --- | --- |
| `SYNC_FAILED` | `sandbox.create` (a copy in failed: nothing is left) and `sandbox.destroy` with `sync: "required"` (a copy back failed or met a changed host folder: the sandbox stays). Never `sandbox.sync`: there a mount that fails is `status: "failed"` in the result. A mount over a `[sync]` limit at create is `-32602`, before anything is created |
| `CONNECTION_LOST` | `process.cancel` only: the one client call that travels on the server's control connection to the sandbox. **`process.spawn` never answers it.** A spawn opens a connection of its own: when that cannot be opened the answer is `UNAVAILABLE` (nothing ran); when it drops before the ack the server closes the process connection without an answer; when it drops after the ack the record stream ends without `EXIT` (the SDK's `lost`). `sandbox.sync` and `sandbox.destroy` use connections of their own too, and report a drop per mount or as `SYNC_FAILED` |

Two codes share the name `LIMIT_EXCEEDED`: the server's `-32104` and `crabd`'s `-32011` (the
guest's process limit, passed through `process.spawn`). Compare the number, not the name.

Params and env values are never logged. The server logs the uid, the sandbox, the process id,
`argv[0]` and the number of env variables.
