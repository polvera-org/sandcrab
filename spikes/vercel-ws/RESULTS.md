# Spike: `crabd` in a Vercel Sandbox, over WebSocket

2026-12-01. Question: can a hosted cloud sandbox be a Sandcrab backend without breaking
"one guest protocol across all backends"? Answer: **yes**. Throwaway code, not a design.

## What was run

- `start-sandbox.mjs` (Node, `@vercel/sandbox` 5.0.0): creates a sandbox (default image, 2 vCPU,
  4 GB, region `iad1`, port 8080 exposed), uploads the static `crabd` (x86_64 musl, unchanged,
  commit `0eb238b`), a token file and `bridge.cjs`, starts
  `crabd serve --tcp 127.0.0.1:7000 --auth-token-file tok` and the bridge.
- `bridge.cjs`: 60 lines, WebSocket (binary messages) to TCP, inside the sandbox.
- `src/main.rs`: a `WsConnector` (about 40 lines) implementing `sandcrab_core::Connector`, wrapped
  in the existing `AuthConnector`. Everything above it is unchanged core code: auth frame,
  `wait_ready`, the multiplexed `CrabdClient`, process connections.

The Vercel credentials stayed on the control host; the client only got the port URL and the
one-time `crabd` token.

## Results

Client on `kvm-dedicated` (7.5 ms ping to a public anycast address), sandbox in `iad1`.

| Step | Measured |
| :--- | :--- |
| `Sandbox.create` (control host: `mac-m2`, about 200 ms from the region) | 0.67 to 0.75 s |
| Upload `crabd` (5.9 MB) + start, same host | about 2.5 s (upload is 2 s of it) |
| Connect + auth + `hello` | 140 to 290 ms |
| `bash true`, 50 calls | p50 18.8 ms, p95 42.7 ms |
| `file_read`, 50 calls | p50 17.4 ms, p95 20.9 ms |
| 16 x `bash "sleep 0.2"` at once, one connection | 246 ms in total |
| Process connection (own WebSocket): open | 146 to 182 ms |
| Sync in, 200 files, 1.5 MiB tar.gz | 0.46 s |
| Sync out, same | 0.26 s |
| Sync in, 2000 files, 15.3 MiB tar.gz | 3.1 s (4.9 MiB/s) |
| Sync out, same | 1.05 s |

For scale: the provider's own exec API took about 275 ms per call from `mac-m2`, where a raw
WebSocket echo through the same port took 197 ms. So the protocol adds no round trip of its own;
latency is the network path.

Also checked:

- A WebSocket idle for 120 s stayed open.
- `sudo` works (root in the guest). No `/dev/kvm`; `/dev/fuse` exists.
- `169.254.169.254` is not reachable from the sandbox.
- `networkPolicy: 'deny-all'` can be set on a running sandbox: outbound fails, the exposed port
  still answers. So `none` and `unrestricted` both map, with inbound control kept.
- 24 of 24 full runs passed after one bridge fix. Before it, 2 of 7 runs lost a connection
  during sync in: the bridge destroyed its socket when `crabd` closed, dropping bytes not yet
  sent. That was the bridge's bug, not the provider's proxy.

## What this does not show

- No reconnect logic. The provider documents that WebSocket connections "can close"; none did
  in about 15 minutes of use, but a real backend needs to survive it (calls are not idempotent).
- No custom image: `crabd` was uploaded at start. A baked image would remove the 2 s upload.
- No snapshots, Drives, persistent sandboxes, regions, quotas under load, or cost under load.
- Sync is a plain `tar` through a process connection: no delta, no safe unpack on the way
  back (`archive::unpack_safe` exists and would be used), no limits.
- The port URL is public. The only guard is the `crabd` token (256 bits, constant-time check,
  16 pre-auth connections). Good enough for a spike; a design should decide whether that is
  the final answer.
- One provider, one region, one afternoon, one client host.

## What a real backend needs

1. **WebSocket listener in `crabd`** (`serve --ws <addr>`), replacing the Node bridge. The
   sandbox image then needs nothing but `crabd`.
2. **`sandcrab-backend-vercel`**: a small owned HTTP client for create / stop / status / file
   upload (no official Rust SDK), the `WsConnector`, capabilities
   (`hardware_isolated = true`, `supports_host_dir_mounts = false`).
3. **Workspace sync** as a core concept, not a backend trick: sync in on spawn, sync out on
   demand and on destroy, through the existing safe-unpack path. This is the largest piece and
   the one that touches the public API.
4. **Reconnect** for the control connection, and a clear failure for calls in flight.
5. Provider credentials in the server config, and a pinned `crabd` image per template.
