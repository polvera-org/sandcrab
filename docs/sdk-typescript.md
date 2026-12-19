# TypeScript SDK on server API 1.1

**Use this when** you already use the TypeScript SDK against a 1.0 server and want what 1.1
adds. In [execution.md](execution.md#choose-an-interface) it is the **TypeScript client**
row; a full lifecycle is in the [package README](../sdk/typescript/README.md#a-server-lifecycle-end-to-end).

`@sandcrab/sdk` (`sdk/typescript`) is the TypeScript client for `sandcrab server`. Its
reference, with every call and option, is the package README:
[sdk/typescript/README.md](../sdk/typescript/README.md). This page is the short version of what
server API 1.1 added to it, for someone who already uses the 1.0 SDK. Server side:
[server.md](server.md); a server on the cloud backend: [cloud-vercel.md](cloud-vercel.md); wire:
[protocol.md](protocol.md#server-api-client--sandcrab-server).

Node 26 or later, ESM only, no runtime dependency, no native code.

## What changed from 1.0

Nothing was removed, and no call changed its meaning. A 1.1 SDK works against a 1.0 server
(without the new calls), and a 1.0 SDK works against a 1.1 server.

| New | What it is | Against a 1.0 server |
| --- | --- | --- |
| `mounts: [{ path, mode, delivery: "synced", ignore }]` | A folder copied into the sandbox at create and copied back when you say so, for a backend that cannot share one | Rejects with `SandcrabError` `UNSUPPORTED_FEATURE`; nothing is sent |
| `sandbox.sync({ paths?, onConflict? })` | Copy the read-write synced mounts back now; the sandbox keeps running. Resolves with `{ ok, mounts }`, one status per mount (`synced`, `conflict`, `failed`) | The same rejection |
| `sandbox.destroy({ sync: "skip" })` | Destroy without the copy back. A plain `destroy()` copies back first and, when that fails, rejects with `SyncFailedError` and **does not destroy** | A plain destroy |
| `capabilities().mountsLive`, `.mountsSynced` | Which `delivery` the server's backend serves. Always set | `mountsLive = supports_host_dir_mounts`, `mountsSynced = false` |
| `SyncFailedError` | The server's `SYNC_FAILED` (-32109) | Never seen |
| `ConnectionLostError` | The server's `CONNECTION_LOST` (-32110): the server lost its link to the sandbox while it served the call. `mayHaveRun` is `true`; nothing is sent again | Never seen |
| `sandboxDestroyed` with `reason: "backend_exit"` and `mountsLost` | The sandbox died on its own; the read-write synced mounts named there were not copied back | Never sent |

The SDK checks the server's feature `sync` (`client.server.features`) before it sends any of the
new fields, because a 1.0 server refuses fields it does not know.

## One name to know: `SANDBOX_CONNECTION_LOST`

The wire name of error -32110 is `CONNECTION_LOST`. In the SDK that name was already taken:
`ConnectionError` with `code: "CONNECTION_LOST"` means **your connection to the server** dropped
after a request was sent. So the server's answer about **its link to the sandbox** is a class of
its own, `ConnectionLostError`, with `code: "SANDBOX_CONNECTION_LOST"` (and `rpcCode` -32110).
It is not a `ConnectionError`; your connection is fine. Test with `instanceof`. A spawn answered
that way ends as `lost: true`.

In both cases the call may have run. Decide per call whether running it again is safe.

## Which backend serves what

| Server backend | `mountsLive` | `mountsSynced` | Forwards | Self-test |
| --- | --- | --- | --- | --- |
| Docker, libkrun | yes | no: a `synced` mount is `POLICY_UNENFORCEABLE`, `sync()` resolves with no mounts | yes | yes |
| Vercel | no: a mount without `delivery: "synced"` is `POLICY_UNENFORCEABLE` | yes, for a client whose uid is the server's | no (`POLICY_UNENFORCEABLE`) | no (it needs forwards) |

On the vercel backend also: a sandbox needs a TTL, `resources` must be the provider's sizes
(`vcpu` 1 or an even number, `memory_mb` exactly 2048 per vCPU; the shipped templates ask for
less, so pass `resources`), and a mount's path must lie under one of the server's mount roots,
as for a live mount. Details: [cloud-vercel.md](cloud-vercel.md#through-sandcrab-server-and-the-typescript-sdk).

## Tests, and where they ran

Commands, from `sdk/typescript` (the package README and
[`test/e2e/README.md`](../sdk/typescript/test/e2e/README.md) have the variables):

```sh
pnpm test            # unit tests against the in-process fake server (API 1.1 and 1.0)
pnpm typecheck
pnpm build
SANDCRAB_BIN=... SANDCRAB_CRABD=... pnpm test:e2e      # a real server on Docker (or libkrun)
SANDCRAB_BIN=... SANDCRAB_VERCEL_FAKE=... SANDCRAB_VERCEL_FAKE_CRABD=... pnpm test:e2e:vercel
```

Each of these was run on the integrated branch on 2026-12-03; results per suite are in
[reviews/vercel-backend-results.md](reviews/vercel-backend-results.md#typescript).

Not verified:

- `test/e2e/vercel.test.ts` against the **real provider**. It ran on the fake provider only
  (a real `sandcrab server`, a real `crabd` per sandbox, a loopback stand-in for the provider's
  API). On the fake nothing is read-only, so the SDK's view of a sealed `ro` mount is untested.
- The Docker and libkrun e2e files against a 1.1 server **on macOS**, and the libkrun e2e
  against a 1.1 server on any host: see the results file for what ran.
- The new CI job (`sdk-typescript` in `ci.yml`) on a hosted runner: it has not run on GitHub yet.
- `egress_restricted`: not in the server API, so not in this SDK.
