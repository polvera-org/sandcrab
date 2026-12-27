# Running `sandcrab server`

**Use this when** you operate the sandbox daemon behind the SDKs, or connect a client to it.
In [execution.md](execution.md#choose-an-interface) it is the **Sandbox server** row. It is
not `crab serve`, the agent's Responses API service ([crab.md](crab.md#serve-mode)).

`sandcrab server` is the host daemon behind the SDKs: a JSON-RPC API on a Unix socket, over one
backend you name. The API is in [design/server-and-sdk.md](design/server-and-sdk.md) §5; this
page is for the operator. Host prerequisites per backend are in [hosting.md](hosting.md).

Versions: the server speaks **server API 1.1** to its clients and still serves 1.0 clients
(1.1 only adds: synced mounts, `sandbox.sync`, `sync` on destroy;
[protocol.md](protocol.md#server-api-client--sandcrab-server)). To `crabd` it speaks
**protocol 0.4**, and both sides refuse another version: after an upgrade, install the
`crabd` of the same build (`scripts/build-crabd.sh`) before you start the server.

| Host | How it runs |
| --- | --- |
| Linux | A root service under systemd, socket in `/run/sandcrab-server/` ([below](#linux-a-root-service)) |
| macOS | A child process of its client, on libkrun ([below](#macos-a-child-of-the-client)) |
| Any, sandboxes in the cloud | `backend = "vercel"`: mounts are copied in and back, never shared ([below](#the-vercel-backend-synced-mounts)) |

## Linux: a root service

The server runs as root: Docker access is root-equivalent anyway, and root can open every
allowed mount root and reach the `crabd` socket of a sandbox that runs as another user.

### Install

```bash
# The binary and the static crabd (scripts/build-crabd.sh builds it).
sudo install -m 0755 target/release/sandcrab /usr/local/bin/sandcrab
sudo install -D -m 0755 target/x86_64-unknown-linux-musl/release/crabd /usr/local/lib/sandcrab/crabd

# Templates, built and pinned in the service's state root.
sudo mkdir -p /etc/sandcrab && sudo cp -r templates /etc/sandcrab/templates
sudo SANDCRAB_HOME=/var/lib/sandcrab /etc/sandcrab/templates/build.sh base

# A group for the clients (log in again after joining it), and a directory clients may
# mount, owned by the client so it can make its run folders there.
sudo groupadd --system sandcrab
sudo usermod -aG sandcrab <client user>
sudo install -d -o <client user> -g <client user> /srv/sandcrab

# Config and unit.
sudo install -m 0644 packaging/systemd/server.toml /etc/sandcrab/server.toml   # then edit it
sudo install -m 0644 packaging/systemd/sandcrab-server.service /etc/systemd/system/
sudo systemctl edit sandcrab-server   # [Service] ReadWritePaths=/srv/sandcrab (see below)
sudo SANDCRAB_HOME=/var/lib/sandcrab SANDCRAB_CRABD=/usr/local/lib/sandcrab/crabd \
  sandcrab doctor --server-config /etc/sandcrab/server.toml
sudo systemctl daemon-reload && sudo systemctl enable --now sandcrab-server
```

The unit ([`packaging/systemd/sandcrab-server.service`](../packaging/systemd/sandcrab-server.service))
restarts the server on failure, keeps `/run/sandcrab-server` across restarts
(`RuntimeDirectoryPreserve=yes`), and turns on ordinary hardening (`ProtectSystem=strict`,
`NoNewPrivileges`, `AF_UNIX` only, kernel tunables and modules protected). It is written for the
Docker backend. **Add every read-write mount root to `ReadWritePaths=`**: with
`ProtectSystem=strict` (and `ProtectHome=read-only` for roots under `/home`) the server cannot
write there otherwise, and the self-test makes its scratch directory in one. Put it in a drop-in
(`systemctl edit`), so reinstalling the unit does not drop it.

The doctor needs the same `SANDCRAB_HOME` and `SANDCRAB_CRABD` as the unit; without
`SANDCRAB_CRABD` its `crabd` check fails.

Templates are Docker images with shared tags (`sandcrab/base:0.1.0`). If a user on the host
already built and pinned them under their own `SANDCRAB_HOME`, rebuilding as root moves the tag
and that user's pin no longer matches (their spawns are refused until they repin). Either
adopt the existing image for the service (`sudo SANDCRAB_HOME=/var/lib/sandcrab sandcrab
--templates-dir /etc/sandcrab/templates template pin base`) or rebuild and repin for both.

The server raises its soft `RLIMIT_NOFILE` to the hard limit (at most 65536; the unit sets
`LimitNOFILE=65536`) and sizes its caps from it, so a busy server refuses with
`LIMIT_EXCEEDED` instead of running out of descriptors: connections of all kinds (at most 1024,
a quarter of the limit, the `max_connections` in `server.hello`) and forwarded connections
across all sandboxes (at most 4096, an eighth of the limit; one past the cap is refused, so the
program in the sandbox sees its connection closed).

### Config keys

`sandcrab server --config FILE` reads TOML; flags override the file. Unknown keys are refused.

| Key | Default | Meaning |
| --- | --- | --- |
| `socket` | (required) | Socket path. Its directory holds the socket and nothing else |
| `socket_mode` | `"0600"` | Socket mode, octal |
| `socket_group` | none | Socket group (name or gid), for a client in another uid with `0660` |
| `allow_uids` | the server's own uid | Peer uids admitted, checked on every connection. A root server must list the client's uid |
| `backend` | (required) | `docker`, `libkrun`, `vercel`, or `firecracker` (Linux builds). Never a fallback. Firecracker parses but is not a served backend: it refuses forwards, mounts and the server's process options, so use it through the CLI or SDK directly ([hosting.md](hosting.md#host-setup), [execution.md](execution.md#where-each-backend-runs-and-how-it-is-chosen)) |
| `state_dir` | `$SANDCRAB_HOME`, else `~/.sandcrab` | The backend's state |
| `templates_dirs` | `./templates`, `<state>/templates` | Template directories, first wins |
| `default_template` | none | Used when a create names no template |
| `selftest_on_start` | none | Templates whose self-test runs once at start, in the background |
| `allow_root_user` | `false` | May a client ask for uid or gid 0 in a sandbox |
| `allow_sandbox_uids` | none | Inclusive `[first, last]` uid ranges a client may name as its sandbox's uid besides its own, e.g. `[[60000, 62999]]` |
| `allow_sandbox_gids` | none | The same for the sandbox's gid besides the client's own gid |
| `[limits] max_sandboxes` | `64` | Sandboxes alive at once, all clients together. Raise it for many concurrent runs |
| `[limits] max_vcpu` | `8` | Most CPUs of one sandbox, whether the client or the template asks for them |
| `[limits] max_memory_mb` | `16384` | The same for its memory |
| `[limits] default_ttl_secs` | `1800` | TTL of a sandbox created without one |
| `[limits] max_ttl_secs` | `86400` | Longest TTL a client may ask for. On vercel it is capped by the provider session limit ([below](#the-vercel-backend-synced-mounts)) |
| `[limits] max_disk_mb` | `32768` | Largest `resources.disk_mb` a client may ask for (the scratch drive on libkrun and Firecracker; Docker does not enforce `disk_mb`) |
| `[[mount_roots]] path`, `mode` | none | Host directories clients may mount (`rw`: ro and rw; `ro`: ro only). No roots: every mount is refused. Synced mounts need them too |
| `[sync] max_bytes` | `2147483648` | Bytes of file content in one synced mount, uncompressed (2 GiB) |
| `[sync] max_entries` | `200000` | Directories, files and symlinks in one synced mount |
| `[sync] max_file_bytes` | `1073741824` | Bytes of one file in a synced mount (1 GiB) |
| `[sync] max_concurrent` | `8` | Syncs at once, for the whole server; one more waits |
| `[sync] allow_git_control_writes` | `false` | May a copy back write git's control files on the host. See [what a copy back never writes](#what-a-copy-back-never-writes) |
| `[vercel]`, `[vercel.images]` | none | The vercel backend's table: required with `backend = "vercel"`, ignored otherwise. Keys in [design/cloud-backend-vercel.md](design/cloud-backend-vercel.md) §5.6; unknown keys are refused |

Flags of `sandcrab server`: `--config`, `--socket`, `--socket-mode`, `--socket-group`,
`--allow-uid` (repeatable), `--mount-root PATH[:ro|:rw]` (repeatable), `--default-template`,
`--max-sandboxes`, `--allow-root-user`, `--lifeline-stdin`. The global flags `--backend`,
`--state-dir`, `--templates-dir` and `--vercel-config` (another file for the `[vercel]` table)
apply too.

Limits that are not config keys:

| Limit | Value |
| --- | --- |
| Connections of all kinds | 1024, or a quarter of the soft fd limit if that is less |
| Forwarded connections, all sandboxes | 4096, or an eighth of the soft fd limit if that is less |
| Requests in flight per control connection | 64 (then the server stops reading) |
| Processes per sandbox | 64 |
| Mounts per sandbox | 16; 4 on libkrun x86_64 ([Known limits](#known-limits)) |
| Forwards per sandbox | 16; 64 connections per forward, 256 per sandbox |
| `resources` per sandbox | `pids_max` 8192, `nofile` 1048576 |
| Labels per sandbox | 16 |
| First frame of a connection | within 2 s |

Over any limit is `LIMIT_EXCEEDED {what, limit}`; nothing queues. `server.hello` reports the
limits in force.

`sandcrab doctor --server-config FILE` (run it as the server's user, with the same
`SANDCRAB_HOME`) checks that the file parses, the socket directory would pass the start check,
the allow list, that every mount root exists and lies outside the state directory, the backend
preflight, and that the templates the config names are present and pinned.

### The sandbox user

A sandbox runs as its client's uid and gid (the peer credentials of the connection). A
`sandbox.create` that names another `user` is refused with `POLICY_UNENFORCEABLE` unless the
uid lies in an `allow_sandbox_uids` range and the gid is the client's own or lies in an
`allow_sandbox_gids` range; uid or gid 0 always needs `allow_root_user`. The reason: a sandbox
can leave a setuid or setgid file in a read-write mount, and the host honours it as that user
(Docker cannot mount a bind mount `nosuid`). Allow only ranges of throwaway users that own
nothing and are in no privileged group, and keep the mount roots on a filesystem mounted
`nosuid` where you can. A root client may name any user.

A server that is not root and serves another uid than its own on Docker needs
`SANDCRAB_DOCKER_TRANSPORT=tcp` ([hosting.md](hosting.md#build-and-check)); over the default
transport such a create is refused.

This rule is for live mounts. On a backend that only copies mounts (vercel) it does not apply:
see [below](#the-vercel-backend-synced-mounts).

### A client in a container

Bind-mount the socket's **directory** into the client's container, not the socket file:

```bash
docker run --user <uid>:<gid> -v /run/sandcrab-server:/run/sandcrab-server \
  --group-add "$(getent group sandcrab | cut -d: -f3)" -v /srv/sandcrab:/srv/sandcrab ...
```

A bind mount of the file pins its inode, and the server replaces the socket at every start.
The directory survives restarts, so the client's mount stays valid. The client's uid must be in
`allow_uids` (the uid as the host kernel sees it), and its numeric gid list must hold the
socket's group. Directories it passes as mounts must be host directories bound into its
container at the same absolute path, under a mount root.

### SSH into a sandbox

The API publishes no ports, and SSH needs none: for each connection of an SSH client, start
`sshd -i` in the sandbox with `process.spawn` (`stdin: "pipe"`) and carry the bytes. `ssh`, `scp` and
`rsync` then work, and the `sshd` ends with its connection. The `general` template has
`openssh-server` and `rsync` (about 5 MB). An image built before they were added does not: build and pin it again
with `templates/build.sh general`, and for vercel push it again with `templates/push-vercel.sh general`.

```text
/usr/sbin/sshd -i -e -f /dev/null
  -o HostKey=<dir>/host_key -o AuthorizedKeysFile=<dir>/authorized_keys -o StrictModes=no
  -o 'Subsystem=sftp internal-sftp' -o 'SetEnv=<NAME>=<value> <NAME>=<value> ...'
  -o DisableForwarding=yes -o PasswordAuthentication=no -o KbdInteractiveAuthentication=no -o PermitRootLogin=no
```

This is one argv, written here on several lines: what is in quotes is one argument.

- `<dir>` is a directory of its own with mode 0700, outside every mount (`umask 077; mktemp -dt ssh.XXXXXX` makes
  one in `/tmp`): in a mount, the private host key would lie in the host's folder.
- Make the host key there (`ssh-keygen`, the image holds none), send `authorized_keys` through the stdin of
  `process.spawn`, and read the public host key from its output. The SSH client puts that in a `known_hosts` of
  its own and connects with `StrictHostKeyChecking=yes`.
- Every program in the sandbox runs as the same user, so it can read the host key and change
  `authorized_keys`. The keys protect the way in, not one program in the sandbox from another.
- **The sandbox user needs a passwd entry**, or `sshd` refuses every login. The templates have one
  for uid 1000 (`sandcrab`). A client with another uid (501 on a Mac) names `user: "1000:1000"`, which
  the server allows only with `allow_sandbox_uids = [[1000, 1000]]` and the same for
  `allow_sandbox_gids` ([The sandbox user](#the-sandbox-user)). A sandbox that runs as root gets no login
  (`PermitRootLogin=no`).
- On vercel a sandbox runs as `1001:1001` by default, which has no passwd entry: name `user: "1000:1000"` there
  too. In upload mode 1000 is the command user, so that also needs `[vercel] allow_command_user = true`
  ([below](#the-vercel-backend-synced-mounts)).
- `Subsystem`: `scp` and `sftp` need it.
- `SetEnv`: a session gets nothing of the image's environment, nor of the `env` that `process.spawn` gave `sshd`.
  Pass what the image sets (`docker image inspect -f '{{json .Config.Env}}' <image>`), all in one `SetEnv`:
  `sshd` ignores a second one. Quote a value that has a space or a quote, with `\` before `"` and `\`:
  `NAME="a b"`. Unquoted, `sshd` exits and every login fails. Without `PLAYWRIGHT_BROWSERS_PATH=/opt/ms-playwright`, Playwright does not find
  the browsers of `general`. A session starts in the home directory, not in the working directory of the sandbox.
- The last line leaves the key as the only way in, and turns off forwards. `sshd` allows agent forwarding by
  default: a client with `ForwardAgent yes` would lend every key in its agent to the code in the sandbox.
- `StrictModes=no`: `sshd` refuses a key file below a directory that others can write to, and in the
  templates `/tmp`, the home and `/workspace` all are (1777: a sandbox may run as any uid). The mode 0700 of
  `<dir>` keeps other users out instead.
- A connection is one of the sandbox's 64 processes. A lost connection to the server stops its `sshd` and
  what ran in it.

`crates/sandcrab-cli/tests/server_ssh.rs` does all of this with the Rust client
(`sandcrab_sdk::server_client`).

### Upgrade and restart

A server restart ends every run. Sandboxes, labels and TTLs live only in the server's memory, a
stop destroys every sandbox, and a new server removes what a crashed one left on Docker (owned
containers only; libkrun VMs die with their helper's lifeline). A new server cannot pick up an
old sandbox and does not try.

What a client sees during `systemctl restart`:

1. `server.shutdown {grace_ms: 5000}` on its control connection (the SDK's `shutdown` event).
   New requests get `SHUTTING_DOWN`.
2. Every running process is cancelled with a 5 s grace; its exit arrives if the relay can pass it
   on, otherwise the SDK reports it as `lost`.
3. Every sandbox is destroyed, the socket is removed, the control connection closes (`disconnect`).
4. The SDK reconnects with backoff (50 ms to 2 s). Measured on `dev-vps`: `connect` again 255 ms
   after `disconnect`, through a container's directory mount. The old sandbox ids now answer
   `SANDBOX_NOT_FOUND`.

So, for an upgrade:

1. Clients drain: stop starting runs, let the running ones finish (or cancel them).
2. Install the new binary, then `sudo systemctl restart sandcrab-server`.
3. Clients reconnect; `server.hello` tells them the new version. A client older than the server's
   previous minor version is refused with `UNSUPPORTED_VERSION`.

If the server crashes, the unit restarts it after 2 s (`Restart=on-failure`), and the new server
removes the predecessor's containers before it listens. A client killed mid-run leaves its
sandboxes running until their TTL; a new client of the same uid finds them with
`listSandboxes({labels})` and destroys them.

## macOS: a child of the client

No launchd service. The client makes a private directory (mode `0700`) and starts the server as
its child, on libkrun, with a pipe on its stdin:

```bash
sandcrab --backend libkrun server --socket "$DIR/server.sock" --lifeline-stdin \
  --mount-root /Users/dev/work:rw
```

`--lifeline-stdin` stops the server when its stdin reaches end-of-file. The client holds the
pipe open, so a client that dies takes its server and its sandboxes with it. Client, server and
the libkrun helper run as one user, so the default allow list (the server's own uid) is right,
and so is the default sandbox user. Measured on `mac-m2`: after a `SIGKILL` to the client, the
server and every `sandcrab-krun` helper were gone 0.14 s later, with nothing left behind.

Before the first start: install the helper (`sandcrab libkrun install`, [hosting.md](hosting.md#22-libkrun-on-macos)),
build and pin the templates with Docker Desktop (`templates/build.sh ts-dev`), and run one
sandbox of each template once (`sandcrab --backend libkrun run -t ts-dev -- true`) to fill the
rootfs cache; the first build takes 7 to 20 s. Keep `SANDCRAB_HOME` and the socket directory
short: Unix socket paths are limited to about 100 bytes.

A Node client:

```ts
import { spawn } from "node:child_process";
import { mkdtempSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import { setTimeout as sleep } from "node:timers/promises";
import { connect } from "@sandcrab/sdk";

const dir = mkdtempSync(path.join(tmpdir(), "sc-")); // created 0700
const socketPath = path.join(dir, "server.sock");
const server = spawn(
  "sandcrab",
  ["--backend", "libkrun", "server", "--socket", socketPath, "--lifeline-stdin",
   "--mount-root", "/Users/dev/work:rw"],
  { stdio: ["pipe", "inherit", "inherit"] }, // keep server.stdin open: it is the lifeline
);

let client;
for (let i = 0; !client; i++) {
  try {
    client = await connect({ socketPath });
  } catch (e) {
    if (i === 100 || server.exitCode !== null) throw e;
    await sleep(50);
  }
}
// ... use the client. To stop: await client.close(); server.stdin.end();
```

Mount paths under `/tmp` arrive in the sandbox as `/private/tmp/...`; use the SDK's
`resolvedPath` for `cwd` and env.

## The vercel backend: synced mounts

With `backend = "vercel"` every sandbox is a microVM at the provider (Vercel Sandbox), on any
host that can reach it: no Docker, no KVM. The server keeps the provider token, the port URL
and the `crabd` token of each sandbox to itself; clients see none of them, in no answer and
in no log line. The backend's own setup (credentials, how `crabd` gets in, limits, cost, and
what is not verified) is in the operator guide [cloud-vercel.md](cloud-vercel.md); the design
is [design/cloud-backend-vercel.md](design/cloud-backend-vercel.md). This section is what
changes for the operator and the client of a server.

```toml
socket = "/run/sandcrab-server/server.sock"
backend = "vercel"
state_dir = "/var/lib/sandcrab"

[[mount_roots]]
path = "/srv/sandcrab"
mode = "rw"

[sync]
max_bytes = 2147483648
max_entries = 200000
max_concurrent = 8

[vercel]
team_id = "team_..."
project_id = "prj_..."
token_file = "/etc/sandcrab/vercel-token"   # 0600; or SANDCRAB_VERCEL_TOKEN
max_session_secs = 86400                    # the plan's session limit

[vercel.images.base]                        # as templates/push-vercel.sh prints it
image = "<repo>@sha256:<digest>"
env = ["PATH=...", "HOME=/home/sandcrab"]   # the image's ENV
```

This example is image mode, verified with the `base` template only. Upload mode adds
`crabd = "upload"`, `crabd_path` and `crabd_sha256` to `[vercel]`, with the provider's managed
image under `[vercel.images]`: [cloud-vercel.md](cloud-vercel.md#config). On the Hobby plan
`max_session_secs` is 2700.

The `[vercel]` table sits in the server config (`sandcrab server --config FILE`); with
`--vercel-config OTHER` it is read from that file instead. The token is never in a config
file. Calls to the provider's API honour `HTTPS_PROXY` when it is set in the server's
environment: the request is TLS end to end (`CONNECT`), so the proxy sees the provider's
host name and no token. The connection to a sandbox's port uses no proxy. `sandcrab doctor --server-config FILE` runs the vercel checks with that table.

**One server per user.** On this backend the server process itself reads the host folder of
a mount and writes it back, with the rights of the user it runs as. The uid of the client
plays no part, and the kernel checks nothing for it (on a live mount the sandbox runs as the
client, and the kernel does). So a synced mount, and `sandbox.sync`, are served only to a
client whose uid **is** the server's effective uid; any other client gets
`POLICY_UNENFORCEABLE`, whatever `allow_uids` and the mount roots say. Do not run this
backend as the root service described above for several users: run `sandcrab server` as each
user who needs it (a user unit, or the launchd agent on macOS), with that user's own socket,
state directory and token file. Sandboxes without mounts are still served to every allowed
uid, and each uid still sees only its own sandboxes.

**Mounts are copied, never shared.** Nothing in the cloud can see a host folder, so:

| | |
| --- | --- |
| A mount must say `delivery: "synced"` | A mount without it asks for a live mount and is refused with `POLICY_UNENFORCEABLE`; the server never turns one into the other. `server.capabilities` says `mounts_live: false`, `mounts_synced: true` |
| Copied in at create | The whole folder, minus the mount's `ignore` patterns. A folder over a `[sync]` limit fails the create (`-32602`, naming the mount and the limit) before anything is created |
| Copied back by `sandbox.sync` and by `sandbox.destroy` | Read-write mounts only; a `ro` mount is sealed in the sandbox and never copied back. Host edits during the run do not reach the sandbox |
| The mount roots apply | A synced mount reads and writes the host folder, so it must lie under a `[[mount_roots]]` entry at a sufficient mode, exactly like a live one (`MOUNT_NOT_ALLOWED`) |
| Files copied back | Belong to the server's user (which is the client's: see above), with setuid, setgid and sticky bits removed |
| A host folder that changed since the copy in | That mount's status is `conflict` and nothing is written; `on_conflict: "overwrite"` forces it. At a destroy it counts as a failed copy back |
| A destroy that cannot copy back | Answers `SYNC_FAILED` and **the sandbox stays** until its TTL, because it holds the only copy. Try again, look at `sandbox.sync` for the mount that fails, or destroy with `sync: "skip"` to discard the changes. `sandbox.destroy_by_label` leaves such a sandbox in `remaining` |
| At the TTL | One more attempt, then the sandbox is destroyed; what could not be copied is named in `mounts_lost` of `sandbox.destroyed` |

### What a copy back never writes

Everything that comes back from a sandbox was written by the code it ran. The server unpacks
it into a private staging folder first and then mirrors it over the host folder, with three
rules that hold whatever the sandbox sends:

- **Ignored paths.** A path the mount's `ignore` patterns match is left as it is on the
  host: not written, not deleted. Patterns match by bytes, but a filesystem that folds
  letter case or normalises Unicode (APFS on macOS by default) sees `.GIT` and `.git` as
  one name. So a name from the sandbox that is another spelling of an existing host entry
  fails that mount's copy back (status `failed`, the error names both spellings), and on
  macOS so does a name that matches an ignore pattern only when case is ignored. What was
  mirrored before the offending name stays mirrored: the mirror is not atomic.
- **Git's control files.** In every `.git` directory of the tree (and its `modules/` and
  `worktrees/`), `hooks/`, `config`, `config.worktree` and `commondir` are kept as they are
  on the host, whether or not `.git/` is ignored: a sandbox that could write them would run
  code on the host at your next `git commit`. They are still copied **in**, so `git` works in
  the sandbox, and commits made there come back (objects, refs, `HEAD`, the index). What
  does not come back is a change to the repository's configuration, for example a new
  remote or the upstream of a new branch; the server logs a warning when the sandbox changed
  one of these files. `[sync] allow_git_control_writes = true` turns the rule off. It does
  not apply to a managed workspace without ignore patterns, which is swapped in as a whole.
- **Limits.** More entries or bytes than `[sync]` allows, counting what the ignore patterns
  drop, fail the copy back before the host folder is touched.

Symlinks come back as they are: a link from the sandbox with an absolute target or one with
`..` is stored verbatim and never followed by Sandcrab, as on a live mount. A host tool that
follows links in a synced folder (an archiver, an editor) is on its own.

This is a narrow guard. The rest of the tree (build scripts, `package.json`, editor task
files, a `Makefile`) is what the sandbox made of it, exactly as with a live mount: review it
like any change from an untrusted author before you run it.

What else differs from a local backend:

- **TTL.** A provider session cannot be unbounded: `ttl_secs: null` is `POLICY_UNENFORCEABLE`.
  `[limits] max_ttl_secs` (and the default TTL with it) is capped at start to
  `[vercel] max_session_secs` less 120 s, the time kept for the copy back at the TTL;
  `server.hello` reports the capped values. A longer `sandbox.set_ttl` extends the provider
  session first.
- **The sandbox user.** The rule "a sandbox runs as its client's uid" does not apply: no host
  file is ever written as the sandbox user. Without `user` a sandbox runs as
  `[vercel] sandbox_user` (default `1001:1001`); a `user` needs no `allow_sandbox_uids`
  range. Uid or gid 0 still needs `allow_root_user`. The uid the provider runs commands as
  (`[vercel] command_user_uid`: by default root in image mode, `1000` in upload mode) is
  refused with `POLICY_UNENFORCEABLE`, as a `user` and as `sandbox_user`: it is root or has
  password-less `sudo`, so tools would be root in the sandbox and could undo the seal of a
  read-only mount. `[vercel] allow_command_user = true`
  allows it.
- **Not served.** Forwards (`POLICY_UNENFORCEABLE`), `resources` the provider does not offer
  (`vcpu` 1 or an even number, 2048 MiB per vCPU), and the self-test: it needs forwards, so
  its report is "isolation not proven" and `selftest_on_start` only logs that.
- **A sandbox that dies** (the provider ended the session, or stopped it from outside) is
  noticed: `sandbox.destroyed` with reason `backend_exit` and the read-write mounts in
  `mounts_lost`. The host folders are intact and as old as the last sync. See
  [Notifications](#notifications).
- **A restart ends every cloud run.** The port URLs and tokens live only in the server's
  memory. A stop destroys every sandbox (copying back first, once more on a failure); a new
  server with the same `state_dir` stops and deletes what a crashed one left at the provider
  before it listens. If that list call fails (bad token, provider down) the server does not
  start.
- **Cost.** A sandbox bills for as long as it runs. Prefer short TTLs.

## Processes that outlive their supervisor

Each process runs under its own supervisor in the sandbox, which kills the whole tree on exit,
timeout or cancel and reports `tree_clean`. The program runs as the same user as its
supervisor, so it can kill it. Then nothing is left to stop the tree: the client gets `lost`
(or an exit) with `tree_clean: false`, and whatever the program started keeps running in the
sandbox until the sandbox is destroyed. **A client must destroy a sandbox whose process
reported `tree_clean: false`** before it runs anything else there.

## Self-test

`server.selftest {template}` runs the self-test ([design §8](design/server-and-sdk.md#8-self-test))
for that template on the server's backend: fifteen named lines (no capabilities, no new
privileges, no user namespace, loopback only, external addresses, DNS, gateway and metadata
refused, a forward reaches its target and nothing else and fails closed, nothing visible outside
the mounts, another sandbox unreachable, an exact env, a real tree kill). A line passes only on
a specific refusal; a timeout is `inconclusive`, never a pass.

- **It runs as the calling client.** The two self-test sandboxes run as the caller's uid:gid,
  the user its own sandboxes get by default. A root server therefore tests what its clients get,
  not 0:0. Reports are kept per template and user.
- **`server.capabilities {template}`** carries the summary of the last report for that template
  and the caller's user, with its age. `selftest: null` means it never ran for that user: treat
  it as **not proven**. The TypeScript SDK's `capabilitiesSnapshot()` does.
- **When it cannot run**, it is still a report: `ok: false`, no lines, and a reason that starts
  "isolation not proven" (no read-write mount root, the template is missing or unpinned, the
  backend refused, uid or gid 0 without `allow_root_user`). A run longer than 180 s is
  inconclusive. Neither is ever `ok`.
- **Scratch.** It makes a directory `sandcrab-selftest-<id>` in the first read-write mount root
  and removes it when the run ends. The directory and everything in it are made through
  descriptors, never followed through a symlink, so a client that can write the mount root
  cannot redirect what a root server writes or chowns. Its `ro` and `rw` parts belong to the
  sandbox user (a unit with `UMask=0077` would otherwise make them unreadable to it).
- One run at a time per template. `max_age_secs` returns the last report when it is young
  enough. `selftest_on_start` runs as the server's own uid, or on a root server as the first
  admitted non-root uid with its primary group.
- Measured: 0.5 s on `mac-m2` (libkrun), 1.1 to 1.4 s on `dev-vps` (Docker).

## Notifications

The server sends `sandbox.destroyed` with reason `destroyed` on a destroy and `ttl` when the TTL
reaper ended a sandbox (noticed within about a second), to the owner uid's control connections.
`server.shutdown {grace_ms}` goes to every control connection when the server stops.

`backend_exit` is sent on the vercel backend only, when the provider no longer runs the
sandbox: the server then removes it and the notification carries `mounts_lost`, the read-write
synced mounts whose changes went with it. The server learns of it from a call into the
sandbox that fails: a `sandbox.destroy`, a `process.cancel`, or the one call it makes itself,
at most every 30 s, into a sandbox whose control connection is down (a connection is kept
alive by pings, so it is known to be down within 45 s). Reconnecting takes up to 30 s before
the provider is asked, so count on a minute or so, not a second. A `sandbox.destroy` that
finds the sandbox dead answers `{destroyed: true}` and announces `backend_exit`, not
`destroyed`. `mounts_lost` also comes with `ttl`, when the copy back at the TTL failed.
On Docker and libkrun `backend_exit` is not sent: a sandbox whose container or VM died stays
listed until it is destroyed.

## Many concurrent execs

Every exec in a sandbox shares that sandbox's vCPUs. The templates give 1 (`base`) or 2 (`ts-dev`,
`python-dev`). On `kvm-dedicated`, 8 × 50 concurrent `true` execs in one Docker sandbox with 2 vCPUs
had p95 48 ms against a p50 of 6.5 ms: the container's CPU quota, not the server. For many
concurrent execs in one sandbox, raise `resources.vcpu` (at most 8). For many concurrent runs, use
more sandboxes and raise `[limits] max_sandboxes` (default 64). Creating a sandbox costs about
0.2 s on libkrun on `mac-m2` and 0.4 s on Docker on `dev-vps` (1.5 to 2.7 s on a busy HDD host),
against 5 to 10 ms for a warm exec, so keep sandboxes warm and reuse them.

## Known limits

| Limit | Detail |
| --- | --- |
| A program can kill its supervisor | Its tree then lives until the sandbox is destroyed (above) |
| A backend object that dies by itself | Docker and libkrun: no notification (`backend_exit` is not sent). The sandbox stays listed until a destroy, its TTL or a server stop; calls into it fail. Vercel: `backend_exit`, see [Notifications](#notifications) |
| Vercel: a dead sandbox is noticed late | Up to about a minute after the provider ended it, unless a destroy finds it first. Until then it is listed, `process.spawn` answers `UNAVAILABLE` and `sandbox.sync` reports each mount `failed` |
| Vercel: no forwards, no self-test | Forwards are refused by name; the self-test reports "isolation not proven" |
| Vercel: a server restart ends every run | Sandboxes are not picked up again; what a crashed server left at the provider is removed at the next start with the same `state_dir` |
| A restart ends every run | See [Upgrade and restart](#upgrade-and-restart) |
| libkrun on Linux x86_64: at most 4 devices for mounts | Directory mounts, block-volume workspaces and a NIC share four devices, so 4 mounts with network `disabled`, 3 with `unrestricted`. A fifth is refused before boot with `MOUNT_NOT_ALLOWED {cap}`. `max_mounts` reports it. Apple Silicon is not limited this way (64 measured); the cap there is 16 |
| libkrun on Linux: host deletes show late | A file the guest already looked up still shows in the guest for about 5 s after the host deletes it (virtio-fs caching, measured on `kvm-dedicated`). On macOS the lag is 4 to 5 ms |
| libkrun: file ownership | Files the guest writes appear on the host as the server's uid:gid. A sandbox user other than the server's can read them but not write. On a Mac run sandboxes as the server's uid (the default) |
| macOS: `/tmp` is `/private/tmp` | A mount under `/tmp` appears in the sandbox at `/private/tmp/...`, and new files there get group `wheel` |
| macOS: a root clock worker in every guest | libkrun's `init.krun` keeps a root process for time sync after host sleep. It belongs to libkrun, not to the sandbox user; tools that list guest processes should ignore it |
| libkrun: system directories are not mount targets | Exactly `/bin`, `/sbin`, `/lib*`, `/usr`, `/etc`, `/var`, `/opt`, `/mnt`, `/run`, `/tmp`, `/boot`, `/root`, any direct child of `/usr`, and anything inside `/run` or `/mnt/scratch` are refused. Directories below the others are fine |
| Docker: `disk_mb` | Not enforced (overlay2 needs a quota-capable filesystem). `max_disk_mb` still bounds the request |
| Docker: `nproc` is per host uid | `RLIMIT_NPROC` counts every process of that uid on the host (`capabilities.nproc_scope = "host_uid"`). Leave `limits.nproc` out on Docker and use `resources.pids_max`. `nproc: 1` fails the spawn with `EAGAIN` |
| Templates built as root move the shared tag | Templates are Docker images with shared tags. Rebuilding as root for the service moves the tag under another user's pin; adopt with `template pin` instead (above) |
| `tree_kill` in capabilities | Says `subreaper` when no live sandbox reported the fallback, even before any evidence. The self-test line `tree-kill` is the evidence |
| Self-test sandboxes | Not counted against `max_sandboxes` (at most two per template at a time) |
| `unrestricted` network through the server | Works in the backends' own tests; not run end to end through the server and the SDK |

## Troubleshooting

| Symptom | Cause and fix |
| --- | --- |
| The client gets `EACCES` connecting | Its user is not in the socket group (`usermod -aG sandcrab <user>`, then log in again), or in a container the numeric gid is missing (`--group-add`) |
| `UNAUTHORIZED` right after connecting | The client's uid (as the host kernel sees it) is not in `allow_uids`. A root server admits only root without that key |
| The server does not start: socket directory | The directory is writable by a user other than root and the server's, or a non-socket file sits at the socket path. Use `/run/sandcrab-server`, never `/run/sandcrab` |
| The server does not start: "another server is running on it" | A live server answers on that socket. Stop it, or choose another path |
| Self-test `fs-outside-mounts` fails on a service | The socket is in `/run/sandcrab` (every sandbox has its own there), or an old build made the scratch with the unit's umask. Move the socket to `/run/sandcrab-server` and update |
| Self-test reason "isolation not proven: ... could not run" | No `rw` mount root, a root that is not in `ReadWritePaths=`, a missing or unpinned template. The reason names it |
| `TEMPLATE_ERROR {kind: "pin_mismatch"}` | The image under the tag changed since the pin was made (often: someone rebuilt the template as another user). Repin with the service's `SANDCRAB_HOME` |
| `POLICY_UNENFORCEABLE` on a create with mounts, on vercel | A mount without `delivery: "synced"` asks for a live mount, which a cloud backend cannot serve. Ask for `synced` (the SDK: `delivery: "synced"`) |
| `SYNC_FAILED` on `sandbox.destroy` | A read-write synced mount could not be copied back (the host folder changed, a limit, the sandbox unreachable). The sandbox is still there. `sandbox.sync` names the mount and the reason; `sync: "skip"` destroys without copying back |
| `POLICY_UNENFORCEABLE` on create naming `user` | The requested uid or gid is not the client's own and not in `allow_sandbox_uids` / `allow_sandbox_gids`, or it is 0 without `allow_root_user` |
| `MOUNT_NOT_ALLOWED` | The path is not under a `[[mount_roots]]` entry, has a symlink in it (send the resolved path; the SDK does), nests with another mount, is over the cap, or touches the server's own directories. `data.reason` says which |
| A forward connection closes at once in the sandbox | No control connection serves the sandbox's forwards (the client disconnected; it calls `forward.serve` again after reconnecting), the client's target refused, or a cap. `sandbox.get` shows the per-forward `refused` counters |
| `sandcrab doctor` fails its `crabd` check | `SANDCRAB_CRABD` is not set to the static `crabd` the unit uses |
| `doctor --backend libkrun` exits 1 although libkrun is ready | Templates the doctor checks are not built (`python-dev`, `render`, `general`). Build them or ignore the line |
| Nothing in the journal about refused connections or created sandboxes | They are logged at `info`; the default level is `warn`. Set `Environment=RUST_LOG=info` in a drop-in. Env values, argv beyond `argv[0]` and stdin are never logged at any level |
| Warm execs slow under concurrency | The sandbox's vCPUs ([Many concurrent execs](#many-concurrent-execs)) |
