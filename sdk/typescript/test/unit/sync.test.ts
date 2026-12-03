// Server API 1.1: synced mounts, `sandbox.sync`, destroy with `sync`, the new errors, and the
// same calls against a 1.0 server.

import assert from "node:assert/strict";
import { mkdirSync, mkdtempSync, realpathSync, rmSync, symlinkSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import { test } from "node:test";
import type { TestContext } from "node:test";

import { ConnectionError, ConnectionLostError, errorName, InvalidSpecError, SandcrabError, ServerError, SyncFailedError } from "../../src/index.ts";
import type { SandboxDestroyedEvent, SandboxSpec } from "../../src/index.ts";
import { FakeRpcError } from "../../src/testing/fake-server.ts";
import { setup, until } from "./helpers.ts";

const V11 = { server: { apiVersion: "1.1" } };

/** Two folders: `asked` is a symlink to `resolved`, `other` is a plain folder (resolved). */
function dirs(t: TestContext): { asked: string; resolved: string; other: string } {
  const dir = mkdtempSync(path.join(tmpdir(), "sc-s-"));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  mkdirSync(path.join(dir, "real"));
  mkdirSync(path.join(dir, "other"));
  symlinkSync(path.join(dir, "real"), path.join(dir, "link"));
  const asked = path.join(dir, "link");
  return { asked, resolved: realpathSync(asked), other: realpathSync(path.join(dir, "other")) };
}

const unsupported = (feature: RegExp) => (e: unknown): boolean => e instanceof SandcrabError && !(e instanceof ServerError) && e.code === "UNSUPPORTED_FEATURE" && feature.test(e.message);

test("a 1.1 server names the feature sync; the fake still defaults to 1.0 without it", async (t) => {
  const old = await setup(t);
  assert.deepEqual(old.client.server?.features, ["forwards", "mounts", "selftest"]);
  const { client } = await setup(t, V11);
  assert.equal(client.server?.apiVersion, "1.1");
  assert.deepEqual(client.server?.features, ["forwards", "mounts", "selftest", "sync"]);
});

test("a synced mount goes out with delivery and ignore; a live mount is the 1.0 request", async (t) => {
  const { server, client } = await setup(t, V11);
  const { asked, resolved, other } = dirs(t);
  const sandbox = await client.createSandbox({
    template: "base",
    mounts: [
      { path: asked, mode: "rw", delivery: "synced", ignore: ["node_modules/", "*.log"] },
      { path: other, mode: "ro", delivery: "synced", ignore: [] },
    ],
  });
  assert.deepEqual(server.calls.at(-1), {
    method: "sandbox.create",
    params: {
      template: "base",
      mounts: [
        { path: resolved, mode: "rw", delivery: "synced", ignore: ["node_modules/", "*.log"] },
        { path: other, mode: "ro", delivery: "synced" },
      ],
    },
  });
  assert.deepEqual(sandbox.mounts, [
    { path: asked, resolvedPath: resolved, mode: "rw", delivery: "synced" },
    { path: other, resolvedPath: other, mode: "ro", delivery: "synced" },
  ]);

  // The defaults stay off the wire, also when they are spelled out.
  const live = await client.createSandbox({ template: "base", mounts: [{ path: other, mode: "rw" }, { path: asked, mode: "ro", delivery: "live", ignore: [] }] });
  assert.deepEqual(server.calls.at(-1)?.params, { template: "base", mounts: [{ path: other, mode: "rw" }, { path: resolved, mode: "ro" }] });
  assert.deepEqual(live.mounts.map((m) => m.delivery), ["live", "live"]);
});

test("a malformed synced mount, sync or destroy option is an InvalidSpecError and nothing is sent", async (t) => {
  const { server, client } = await setup(t, V11);
  const { other } = dirs(t);
  const bad: SandboxSpec[] = [
    { template: "base", mounts: [{ path: other, mode: "rw", delivery: "copied" as "synced" }] },
    { template: "base", mounts: [{ path: other, mode: "rw", ignore: ["*.log"] }] },
    { template: "base", mounts: [{ path: other, mode: "rw", delivery: "live", ignore: ["*.log"] }] },
    { template: "base", mounts: [{ path: other, mode: "rw", delivery: "synced", ignore: "*.log" as unknown as string[] }] },
    { template: "base", mounts: [{ path: other, mode: "rw", delivery: "synced", ignore: [""] }] },
    { template: "base", mounts: [{ path: other, mode: "rw", delivery: "synced", ignore: ["/abs"] }] },
    { template: "base", mounts: [{ path: other, mode: "rw", delivery: "synced", ignore: [7 as unknown as string] }] },
    { template: "base", mounts: [{ path: other, mode: "rw", delivery: "synced", ignore: ["x".repeat(1025)] }] },
    { template: "base", mounts: [{ path: other, mode: "rw", delivery: "synced", ignore: Array.from({ length: 257 }, (_, i) => `p${i}`) }] },
  ];
  for (const spec of bad) await assert.rejects(client.createSandbox(spec), InvalidSpecError, JSON.stringify(spec).slice(0, 200));
  assert.equal(server.calls.filter((c) => c.method === "sandbox.create").length, 0);

  const sandbox = await client.createSandbox({ template: "base", mounts: [{ path: other, mode: "rw", delivery: "synced" }] });
  const sent = server.calls.length;
  await assert.rejects(sandbox.sync({ paths: [] }), InvalidSpecError);
  await assert.rejects(sandbox.sync({ paths: ["relative"] }), InvalidSpecError);
  await assert.rejects(sandbox.sync({ onConflict: "force" as "overwrite" }), InvalidSpecError);
  await assert.rejects(sandbox.destroy({ sync: "never" as "skip" }), InvalidSpecError);
  assert.equal(server.calls.length, sent);
});

test("sync: the wire form, paths as asked or resolved, and one status per mount", async (t) => {
  const { server, client } = await setup(t, V11);
  const { asked, resolved, other } = dirs(t);
  const sandbox = await client.createSandbox({
    template: "base",
    mounts: [
      { path: asked, mode: "rw", delivery: "synced" },
      { path: other, mode: "rw", delivery: "synced" },
    ],
  });
  server.syncResults.set(resolved, { files: 3, entries: 5, bytes: 4096 });

  assert.deepEqual(await sandbox.sync(), {
    ok: true,
    mounts: [
      { path: asked, resolvedPath: resolved, status: "synced", error: null, files: 3, entries: 5, bytes: 4096 },
      { path: other, resolvedPath: other, status: "synced", error: null, files: 0, entries: 0, bytes: 0 },
    ],
  });
  // Nothing asked: the request names only the sandbox. `refuse` is the default and stays off the wire.
  assert.deepEqual(server.calls.at(-1), { method: "sandbox.sync", params: { sandbox_id: sandbox.id } });
  await sandbox.sync({ onConflict: "refuse" });
  assert.deepEqual(server.calls.at(-1)?.params, { sandbox_id: sandbox.id });

  const one = await sandbox.sync({ paths: [asked], onConflict: "overwrite" });
  assert.deepEqual(server.calls.at(-1)?.params, { sandbox_id: sandbox.id, paths: [resolved], on_conflict: "overwrite" });
  assert.deepEqual(one.mounts.map((m) => m.path), [asked]);
  await sandbox.sync({ paths: [resolved] });
  assert.deepEqual(server.calls.at(-1)?.params, { sandbox_id: sandbox.id, paths: [resolved] });

  // A handle that knows no mounts resolves the path as create did, and reports the server's path.
  const again = await client.sandbox(sandbox.id).sync({ paths: [asked] });
  assert.deepEqual(server.calls.at(-1)?.params, { sandbox_id: sandbox.id, paths: [resolved] });
  assert.deepEqual(again.mounts.map((m) => [m.path, m.resolvedPath]), [[resolved, resolved]]);

  // A conflict and a failure are statuses, not rejections; the other mount is still synced.
  server.syncResults.set(resolved, { status: "conflict", error: "the host folder changed" });
  server.syncResults.set(other, { status: "failed", error: "the stream ended early" });
  const r = await sandbox.sync();
  assert.equal(r.ok, false);
  assert.deepEqual(r.mounts.map((m) => [m.status, m.error]), [["conflict", "the host folder changed"], ["failed", "the stream ended early"]]);
  const forced = await sandbox.sync({ onConflict: "overwrite" });
  assert.deepEqual(forced.mounts.map((m) => m.status), ["synced", "failed"]);

  // A second sync at once is the server's CONFLICT.
  server.handle("sandbox.sync", () => {
    throw new FakeRpcError(-32108, "a sync of this sandbox is running", { detail: "a sync of this sandbox is running" });
  });
  await assert.rejects(sandbox.sync(), (e: unknown) => e instanceof ServerError && e.code === "CONFLICT");
});

test("destroy: sync stays off the wire by default; a failed copy back keeps the sandbox; skip destroys it", async (t) => {
  const { server, client } = await setup(t, V11);
  const { other } = dirs(t);
  const sandbox = await client.createSandbox({ template: "base", mounts: [{ path: other, mode: "rw", delivery: "synced" }] });
  server.syncResults.set(other, { status: "failed", error: "no space left on device" });

  for (const o of [undefined, {}, { sync: "required" as const }]) {
    await assert.rejects(sandbox.destroy(o), (e: unknown) => {
      assert.ok(e instanceof SyncFailedError);
      assert.ok(e instanceof ServerError);
      assert.equal(e.name, "SyncFailedError");
      assert.equal(e.code, "SYNC_FAILED");
      assert.equal(e.rpcCode, -32109);
      assert.match(e.detail, /no space left on device/);
      return true;
    });
    assert.deepEqual(server.calls.at(-1), { method: "sandbox.destroy", params: { sandbox_id: sandbox.id } });
  }
  assert.equal(server.sandboxes.has(sandbox.id), true, "the sandbox stays: it holds the only copy");
  assert.equal((await sandbox.info()).state, "running");

  assert.equal(await sandbox.destroy({ sync: "skip" }), true);
  assert.deepEqual(server.calls.at(-1), { method: "sandbox.destroy", params: { sandbox_id: sandbox.id, sync: "skip" } });
  assert.equal(server.sandboxes.size, 0);
  assert.equal(await sandbox.destroy({ sync: "skip" }), false);
});

test("an aborted create with synced mounts destroys what was made without copying back", async (t) => {
  const { server, client } = await setup(t, V11);
  const { other } = dirs(t);
  const ac = new AbortController();
  let release!: () => void;
  server.handle("sandbox.create", async (_p, next) => {
    await new Promise<void>((resolve) => (release = resolve));
    return next();
  });
  const p = client.createSandbox({ template: "base", mounts: [{ path: other, mode: "rw", delivery: "synced" }] }, { signal: ac.signal });
  await until(() => server.calls.some((c) => c.method === "sandbox.create"));
  ac.abort();
  await assert.rejects(p);
  release();
  await until(() => server.sandboxes.size === 0 && server.calls.some((c) => c.method === "sandbox.destroy"));
  assert.equal(server.calls.find((c) => c.method === "sandbox.destroy")?.params.sync, "skip");
});

test("a 1.0 server: a synced mount and sync fail here and nothing is sent; the 1.0 calls are unchanged", async (t) => {
  const { server, client } = await setup(t);
  const { asked, resolved, other } = dirs(t);
  await assert.rejects(client.createSandbox({ template: "base", mounts: [{ path: other, mode: "rw", delivery: "synced", ignore: ["*.log"] }] }), unsupported(/delivery: "synced".*does not offer "sync"/));
  assert.equal(server.calls.filter((c) => c.method === "sandbox.create").length, 0, "nothing sent");

  // Live mounts work as before, with no 1.1 field (the fake rejects one, as a 1.0 server does).
  const sandbox = await client.createSandbox({ template: "base", mounts: [{ path: asked, mode: "rw", delivery: "live" }] });
  assert.deepEqual(server.calls.at(-1)?.params, { template: "base", mounts: [{ path: resolved, mode: "rw" }] });
  assert.deepEqual(sandbox.mounts, [{ path: asked, resolvedPath: resolved, mode: "rw", delivery: "live" }]);

  await assert.rejects(sandbox.sync(), unsupported(/sandbox\.sync.*does not offer "sync"/));
  await assert.rejects(sandbox.sync({ paths: [asked], onConflict: "overwrite" }), unsupported(/"sync"/));
  assert.equal(server.calls.filter((c) => c.method === "sandbox.sync").length, 0, "nothing sent");

  // There is nothing to skip on such a server: the destroy goes out as the 1.0 request.
  assert.equal(await sandbox.destroy({ sync: "skip" }), true);
  assert.deepEqual(server.calls.at(-1), { method: "sandbox.destroy", params: { sandbox_id: sandbox.id } });

  // A server that speaks 1.1 but does not name the feature (as `sandcrab server` before it serves sync) is treated the same.
  const mid = await setup(t, { server: { apiVersion: "1.1", features: ["forwards", "mounts", "selftest"] } });
  await assert.rejects(mid.client.createSandbox({ template: "base", mounts: [{ path: other, mode: "ro", delivery: "synced" }] }), unsupported(/"sync"/));
  assert.equal(mid.server.calls.filter((c) => c.method === "sandbox.create").length, 0);
});

test("the fake without the feature sync rejects the 1.1 fields, as a 1.0 server does", async (t) => {
  const { server, client } = await setup(t);
  await assert.rejects(client._request("sandbox.create", { template: "base", mounts: [{ path: "/w", mode: "rw", delivery: "synced" }] }), { code: "INVALID_PARAMS" });
  await assert.rejects(client._request("sandbox.sync", { sandbox_id: "x" }), { code: "METHOD_NOT_FOUND" });
  await assert.rejects(client._request("sandbox.destroy", { sandbox_id: "x", sync: "skip" }), { code: "INVALID_PARAMS" });
  assert.equal(server.sandboxes.size, 0);
});

test("capabilities: mountsLive and mountsSynced from a 1.1 server, and the fallback for a 1.0 server", async (t) => {
  const old = await setup(t);
  const c10 = await old.client.capabilities();
  assert.equal("mounts_live" in c10, false);
  assert.equal(c10.supports_host_dir_mounts, true);
  assert.deepEqual([c10.mountsLive, c10.mountsSynced], [true, false]);
  old.server.handle("server.capabilities", (_p, next) => ({ ...(next() as object), supports_host_dir_mounts: false }));
  const none = await old.client.capabilities("base");
  assert.deepEqual([none.mountsLive, none.mountsSynced], [false, false]);

  const { server, client } = await setup(t, V11);
  const c11 = await client.capabilities();
  assert.deepEqual([c11.mounts_live, c11.mounts_synced, c11.mountsLive, c11.mountsSynced], [true, true, true, true]);
  // A backend with synced mounts only: the server refuses a live mount, it never picks the other delivery.
  server.mountsLive = false;
  const cloud = await client.capabilities();
  assert.deepEqual([cloud.supports_host_dir_mounts, cloud.mountsLive, cloud.mountsSynced], [true, false, true]);
  const { other } = dirs(t);
  await assert.rejects(client.createSandbox({ template: "base", mounts: [{ path: other, mode: "rw" }] }), (e: unknown) => e instanceof ServerError && e.code === "POLICY_UNENFORCEABLE");
  await client.createSandbox({ template: "base", mounts: [{ path: other, mode: "rw", delivery: "synced" }] });
});

test("the server lost the sandbox: ConnectionLostError, not the client's ConnectionError, and never sent again", async (t) => {
  const { server, client } = await setup(t, V11);
  const { other } = dirs(t);
  const sandbox = await client.createSandbox({ template: "base", mounts: [{ path: other, mode: "rw", delivery: "synced" }] });
  const lost = (): never => {
    throw new FakeRpcError(-32110, "the connection to the sandbox was lost", { detail: "websocket closed: 1006", may_have_run: true });
  };
  server.handle("sandbox.sync", lost);
  server.handle("sandbox.get", lost);
  const check = (e: unknown): boolean => {
    assert.ok(e instanceof ConnectionLostError);
    assert.ok(e instanceof ServerError);
    assert.ok(!(e instanceof ConnectionError), "not the client-to-server error");
    assert.equal(e.name, "ConnectionLostError");
    assert.equal(e.code, "SANDBOX_CONNECTION_LOST");
    assert.equal(e.rpcCode, -32110);
    assert.equal(e.mayHaveRun, true);
    assert.equal(e.detail, "websocket closed: 1006");
    assert.deepEqual(e.data, { detail: "websocket closed: 1006", may_have_run: true });
    return true;
  };
  await assert.rejects(sandbox.sync(), check);
  assert.equal(server.calls.filter((c) => c.method === "sandbox.sync").length, 1);
  // A read is sent again after the client's own connection dropped, but not after this answer.
  await assert.rejects(sandbox.info(), check);
  assert.equal(server.calls.filter((c) => c.method === "sandbox.get").length, 1);
  assert.equal(client.connected, true, "the client's connection is fine");

  // The client's own connection lost mid-request is still ConnectionError "CONNECTION_LOST".
  server.handle("sandbox.set_ttl", () => new Promise(() => {}));
  const pending = sandbox.setTtl(1000);
  await until(() => server.calls.some((c) => c.method === "sandbox.set_ttl"));
  server.dropControlConnections();
  await assert.rejects(pending, (e: unknown) => e instanceof ConnectionError && !(e instanceof ConnectionLostError) && e.code === "CONNECTION_LOST");

  assert.equal(errorName(-32110), "SANDBOX_CONNECTION_LOST");
  assert.equal(errorName(-32109), "SYNC_FAILED");
});

test("a spawn answered with the server's CONNECTION_LOST is a lost process: it may have run", async (t) => {
  const { server, client } = await setup(t, V11);
  const sandbox = await client.createSandbox({ template: "base" });
  server.onSpawn((p) => p.fail(-32110, "the connection to the sandbox was lost", { detail: "reset", may_have_run: true }));
  const exit = await sandbox.spawn({ argv: ["x"], env: {} }).exit;
  assert.equal(exit.lost, true);
  assert.equal(exit.treeClean, false);
  assert.equal(exit.unavailable, false);
  assert.equal(exit.rejected, null);
});

test("sandboxDestroyed names the synced mounts lost with a sandbox that died", async (t) => {
  const { server, client } = await setup(t, V11);
  const { resolved, other } = dirs(t);
  const events: SandboxDestroyedEvent[] = [];
  client.on("sandboxDestroyed", (e) => events.push(e));
  const died = await client.createSandbox({
    template: "base",
    mounts: [
      { path: resolved, mode: "rw", delivery: "synced" },
      { path: other, mode: "ro", delivery: "synced" },
    ],
  });
  assert.equal(server.lose(died.id), true);
  const plain = await client.createSandbox({ template: "base" });
  assert.equal(server.lose(plain.id), true);
  await until(() => events.length === 2);
  assert.deepEqual(events, [
    { sandboxId: died.id, reason: "backend_exit", mountsLost: [{ path: resolved }] },
    { sandboxId: plain.id, reason: "backend_exit" },
  ]);
});
