// Synced mounts through the public SDK, on a real `sandcrab server` with the vercel backend
// (docs/design/cloud-backend-vercel.md §10, `ts-e2e`): copy in at create, `sync()`, the copy
// back at `destroy()`, conflicts, a copy back that fails, and a sandbox the provider ends.
//
// The provider is the fake one (CI) or, on demand, the real one: `vercel-harness.ts`. The
// cases hold for both, so everything a program does to a mount goes through `cwd` and
// relative paths, and nothing asserts what only one of them has (a sealed read-only mount
// refuses a write only at the real provider).

import assert from "node:assert/strict";
import { existsSync, mkdirSync, readFileSync, writeFileSync } from "node:fs";
import path from "node:path";
import { after, before, describe, test } from "node:test";

import { ServerError, SyncFailedError } from "../../src/index.ts";
import type { Sandbox, SandboxDestroyedEvent, SandcrabClient } from "../../src/index.ts";
import { deadline, PATH_ENV } from "./harness.ts";
import { LOSS_MS, PROVIDER, VERCEL_SKIP, VERCEL_TEMPLATE, VercelEnv } from "./vercel-harness.ts";

const ENV = { PATH: PATH_ENV };
const LABELS = { e2e: "vercel" };
// The provider's shape: 2048 MiB per vCPU. The `base` template's own 512 MiB is refused.
const RESOURCES = { vcpu: 1, memoryMb: 2048 };

/** Runs a script with the mount (or any guest folder) as its cwd; it must exit 0. */
async function sh(sb: Sandbox, cwd: string, script: string): Promise<string> {
  const r = await sb.exec({ argv: ["/bin/sh", "-c", script], env: ENV, cwd, timeoutMs: 60_000 });
  const out = Buffer.from(r.stdout).toString("utf8");
  assert.equal(r.code, 0, JSON.stringify({ ...r, stdout: out, script }));
  return out;
}

function read(...parts: string[]): string {
  return readFileSync(path.join(...parts), "utf8");
}

function rejectedWith(code: string): (e: unknown) => boolean {
  return (e: unknown) => {
    assert.ok(e instanceof ServerError, `expected a ServerError, got ${String(e)}`);
    assert.equal(e.code, code, e.message);
    return true;
  };
}

describe(`synced mounts on a real server (vercel, ${PROVIDER ?? "no"} provider)`, { skip: VERCEL_SKIP, timeout: 900_000 }, () => {
  let env: VercelEnv;
  let client: SandcrabClient;
  const destroyed: SandboxDestroyedEvent[] = [];

  async function ids(): Promise<string[]> {
    return (await client.listSandboxes()).map((s) => s.sandbox_id);
  }

  before(async () => {
    env = await VercelEnv.start();
    client = await env.server.connect();
    client.on("sandboxDestroyed", (e) => destroyed.push(e));
  });

  after(async () => {
    // `destroyByLabel` leaves a sandbox whose copy back fails; the server's stop ends those.
    await client?.destroyByLabel(LABELS).catch(() => {});
    await client?.close();
    await env?.close();
  });

  test("capabilities name synced mounts only, and a live mount is refused", async () => {
    assert.ok(client.server?.features.includes("sync"), client.server?.features.join(","));
    const caps = await client.capabilities();
    assert.equal(caps.mountsLive, false);
    assert.equal(caps.mountsSynced, true);

    const dir = path.join(env.rwRoot, "live-asked");
    mkdirSync(dir);
    // No `delivery`: a live mount. The server never turns it into a synced one.
    const refused = (e: unknown): boolean => rejectedWith("POLICY_UNENFORCEABLE")(e) && assert.match((e as Error).message, /delivery: synced/) === undefined;
    await assert.rejects(client.createSandbox({ template: VERCEL_TEMPLATE, labels: LABELS, resources: RESOURCES, mounts: [{ path: dir, mode: "rw" }] }), refused);
    await assert.rejects(client.createSandbox({ template: VERCEL_TEMPLATE, labels: LABELS, resources: RESOURCES, mounts: [{ path: dir, mode: "rw", delivery: "live" }] }), refused);
    assert.deepEqual(await ids(), [], "no refused create left a sandbox");
  });

  test("copy in, edit in the sandbox, sync, conflict, overwrite, and the copy back at destroy", async (t) => {
    const proj = path.join(env.rwRoot, "proj");
    const kit = path.join(env.roRoot, "kit");
    mkdirSync(path.join(proj, "sub"), { recursive: true });
    mkdirSync(path.join(proj, "node_modules"));
    mkdirSync(kit);
    writeFileSync(path.join(proj, "a.txt"), "from the host\n");
    writeFileSync(path.join(proj, "sub", "b.txt"), "nested\n");
    writeFileSync(path.join(proj, "node_modules", "dep.js"), "host dependency\n");
    writeFileSync(path.join(proj, "debug.log"), "host log\n");
    writeFileSync(path.join(kit, "tool.txt"), "read only\n");

    const sb = await client.createSandbox({
      template: VERCEL_TEMPLATE,
      labels: LABELS,
      resources: RESOURCES,
      mounts: [
        { path: proj, mode: "rw", delivery: "synced", ignore: ["node_modules/", "*.log"] },
        { path: kit, mode: "ro", delivery: "synced" },
      ],
    });
    t.after(() => sb.destroy({ sync: "skip" }).catch(() => {}));
    assert.deepEqual(
      sb.mounts.map((m) => [m.resolvedPath, m.mode, m.delivery]),
      [
        [proj, "rw", "synced"],
        [kit, "ro", "synced"],
      ],
    );

    // Copied in, without the ignored paths.
    assert.equal(await sh(sb, proj, "cat a.txt sub/b.txt"), "from the host\nnested\n");
    assert.equal(await sh(sb, proj, "ls -A | sort | tr '\\n' ' '"), "a.txt sub ");
    assert.equal(await sh(sb, kit, "cat tool.txt"), "read only\n");

    // The sandbox edits its copy: a change, a new file, a delete, and two ignored paths.
    await sh(sb, proj, "echo edited > a.txt && echo new > c.txt && rm sub/b.txt && mkdir node_modules && echo sandbox > node_modules/made.js && echo sandbox > build.log");
    // The real provider seals the read-only mount (EROFS); the fake does not. Either way
    // nothing of it may come back.
    await sh(sb, kit, "echo changed > tool.txt 2>/dev/null; echo new > new.txt 2>/dev/null; true");
    // A copy, not a share: until a sync the host folder is as it was.
    assert.equal(read(proj, "a.txt"), "from the host\n");
    assert.ok(!existsSync(path.join(proj, "c.txt")));

    const report = await sb.sync();
    assert.equal(report.ok, true, JSON.stringify(report));
    assert.deepEqual(
      report.mounts.map((m) => [m.path, m.resolvedPath, m.status]),
      [[proj, proj, "synced"]],
      "one entry: the read-only mount is never copied back",
    );
    assert.equal(read(proj, "a.txt"), "edited\n");
    assert.equal(read(proj, "c.txt"), "new\n");
    assert.ok(!existsSync(path.join(proj, "sub", "b.txt")), "a delete in the sandbox reaches the host");
    // Ignored in both directions: the host's stay, the sandbox's do not arrive.
    assert.equal(read(proj, "node_modules", "dep.js"), "host dependency\n");
    assert.equal(read(proj, "debug.log"), "host log\n");
    assert.ok(!existsSync(path.join(proj, "node_modules", "made.js")));
    assert.ok(!existsSync(path.join(proj, "build.log")));
    assert.equal(read(kit, "tool.txt"), "read only\n");
    assert.ok(!existsSync(path.join(kit, "new.txt")));

    // One sync per sandbox at a time. 48 MiB that do not compress keep the first one busy.
    await sh(sb, proj, "head -c 50331648 /dev/urandom > big.bin");
    const both = await Promise.allSettled([sb.sync(), sb.sync()]);
    const refused = both.filter((r) => r.status === "rejected");
    const done = both.filter((r) => r.status === "fulfilled");
    assert.equal(refused.length, 1, JSON.stringify(both));
    assert.ok(rejectedWith("CONFLICT")(refused[0]?.reason));
    assert.equal(done[0]?.value.ok, true, JSON.stringify(done[0]?.value));
    assert.equal(readFileSync(path.join(proj, "big.bin")).length, 50331648);
    await sh(sb, proj, "rm big.bin");
    assert.equal((await sb.sync()).ok, true);
    assert.ok(!existsSync(path.join(proj, "big.bin")));

    // The host folder changes behind the sandbox's back: the next sync writes nothing.
    writeFileSync(path.join(proj, "host.txt"), "edited on the host\n");
    await sh(sb, proj, "echo second > a.txt");
    const conflict = await sb.sync();
    assert.equal(conflict.ok, false);
    assert.equal(conflict.mounts[0]?.status, "conflict", JSON.stringify(conflict));
    assert.equal(read(proj, "a.txt"), "edited\n");
    assert.equal(read(proj, "host.txt"), "edited on the host\n");
    // `overwrite`: the sandbox's copy wins, and the host's own change is gone.
    const forced = await sb.sync({ paths: [proj], onConflict: "overwrite" });
    assert.equal(forced.ok, true, JSON.stringify(forced));
    assert.equal(read(proj, "a.txt"), "second\n");
    assert.ok(!existsSync(path.join(proj, "host.txt")));

    // `destroy()` copies back first.
    await sh(sb, proj, "echo last words > d.txt");
    assert.equal(await sb.destroy(), true);
    assert.equal(read(proj, "d.txt"), "last words\n");
    assert.equal(read(proj, "node_modules", "dep.js"), "host dependency\n");
    assert.equal(read(kit, "tool.txt"), "read only\n");
    assert.ok(!(await ids()).includes(sb.id));
    assert.deepEqual(
      destroyed.filter((e) => e.sandboxId === sb.id),
      [{ sandboxId: sb.id, reason: "destroyed" }],
    );
  });

  test("a destroy that cannot copy back rejects with SyncFailedError and keeps the sandbox; sync: \"skip\" gives the changes up", async (t) => {
    const proj = path.join(env.rwRoot, "kept");
    mkdirSync(proj);
    writeFileSync(path.join(proj, "a.txt"), "from the host\n");
    const sb = await client.createSandbox({ template: VERCEL_TEMPLATE, labels: LABELS, resources: RESOURCES, mounts: [{ path: proj, mode: "rw", delivery: "synced" }] });
    t.after(() => sb.destroy({ sync: "skip" }).catch(() => {}));
    await sh(sb, proj, "echo only in the sandbox > work.txt");
    // The host folder changed since the copy in: at a destroy that is a failed copy back.
    writeFileSync(path.join(proj, "a.txt"), "changed on the host\n");

    await assert.rejects(sb.destroy(), (e: unknown) => {
      assert.ok(e instanceof SyncFailedError, `expected a SyncFailedError, got ${String(e)}`);
      assert.equal(e.code, "SYNC_FAILED");
      assert.ok(e.detail.length > 0);
      return true;
    });
    assert.ok((await ids()).includes(sb.id), "the sandbox holds the only copy and stays");
    assert.equal(await sh(sb, proj, "cat work.txt"), "only in the sandbox\n", "and still runs");
    assert.equal(read(proj, "a.txt"), "changed on the host\n");
    assert.ok(!existsSync(path.join(proj, "work.txt")));
    // The same again: nothing changed.
    await assert.rejects(sb.destroy(), SyncFailedError);

    assert.equal(await sb.destroy({ sync: "skip" }), true);
    assert.ok(!(await ids()).includes(sb.id));
    assert.equal(read(proj, "a.txt"), "changed on the host\n");
    assert.ok(!existsSync(path.join(proj, "work.txt")), "skipped: the sandbox's changes are gone");
    assert.equal(await sb.destroy(), false, "already gone");
  });

  test("a sandbox the provider ends: the process is lost, sandboxDestroyed says backend_exit and names the lost mount", async (t) => {
    const proj = path.join(env.rwRoot, "lost");
    const kit = path.join(env.roRoot, "lost-kit");
    mkdirSync(proj);
    mkdirSync(kit);
    writeFileSync(path.join(proj, "a.txt"), "from the host\n");
    const sb = await client.createSandbox({
      template: VERCEL_TEMPLATE,
      labels: LABELS,
      resources: RESOURCES,
      mounts: [
        { path: proj, mode: "rw", delivery: "synced" },
        { path: kit, mode: "ro", delivery: "synced" },
      ],
    });
    t.after(() => sb.destroy({ sync: "skip" }).catch(() => {}));
    await sh(sb, proj, "echo never synced > work.txt");

    const p = sb.spawn({ argv: ["/bin/sh", "-c", "echo up; exec sleep 600"], env: ENV, cwd: proj });
    const stdout = p.stdout[Symbol.asyncIterator]();
    const first = await deadline(stdout.next(), 60_000, "the program's first output");
    assert.equal(Buffer.from(first.value ?? []).toString(), "up\n");
    void (async () => {
      while (!(await stdout.next()).done);
    })().catch(() => {});

    const t0 = Date.now();
    await env.stopAtProvider(sb.id);
    const exit = await deadline(p.exit, LOSS_MS, "the exit of a program in a dead sandbox");
    assert.equal(exit.lost, true, JSON.stringify(exit));
    assert.equal(exit.treeClean, false);

    const gone = (): SandboxDestroyedEvent | undefined => destroyed.find((e) => e.sandboxId === sb.id);
    const seen = (async () => {
      while (!gone()) await new Promise((resolve) => setTimeout(resolve, 100));
    })();
    await deadline(seen, LOSS_MS, "sandboxDestroyed for the dead sandbox");
    console.log(`vercel (${PROVIDER}): a dead sandbox was announced ${Date.now() - t0} ms after the provider ended it`);
    assert.deepEqual(gone(), { sandboxId: sb.id, reason: "backend_exit", mountsLost: [{ path: proj }] }, "the read-write mount is lost, the read-only one is not");
    assert.ok(!(await ids()).includes(sb.id));
    await assert.rejects(sb.sync(), rejectedWith("SANDBOX_NOT_FOUND"));
    // The host folder is intact and as old as the copy in.
    assert.equal(read(proj, "a.txt"), "from the host\n");
    assert.ok(!existsSync(path.join(proj, "work.txt")));
    assert.equal(await sb.destroy(), false);
  });
});
