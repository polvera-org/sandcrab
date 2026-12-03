import { realpath } from "node:fs/promises";
import path from "node:path";

import { AbortedError, InvalidSpecError, SandcrabError } from "./errors.ts";
import { exec } from "./exec.ts";
import type { ExecOptions, ExecOutput } from "./exec.ts";
import { validateForwards } from "./forwards.ts";
import type { ForwardSpec } from "./forwards.ts";
import type { ClientImpl } from "./client.ts";
import type { MountSpec, SandboxCreate, SandboxDestroyParams, SandboxInfo, SandboxSyncParams } from "./generated/api.ts";
import { spawnProcess } from "./process.ts";
import type { ProcessHandle, SpawnOptions } from "./process.ts";

export type Labels = Readonly<Record<string, string>>;

/** A host folder in the sandbox, at the same absolute path. */
export interface SandboxMountSpec {
  path: string;
  mode: "ro" | "rw";
  /**
   * `"live"` (the default): the folder is shared with the sandbox. `"synced"`: it is copied in at
   * create and copied back by `sandbox.sync()` and `sandbox.destroy()` (a `"ro"` mount is never
   * copied back); host edits made during the run do not reach the sandbox. The server never
   * picks the other one: a backend that cannot serve what was asked refuses the create
   * (`POLICY_UNENFORCEABLE`). `"synced"` needs a server with the feature `sync`.
   */
  delivery?: "live" | "synced";
  /**
   * Only with `delivery: "synced"`: glob patterns, relative to the mount root, of paths copied
   * neither in nor back. A trailing `/` means the directory and everything in it.
   */
  ignore?: readonly string[];
}

/** A mount of a sandbox this client created. `path` is what was asked, `resolvedPath` is what the sandbox sees. */
export interface SandboxMount {
  readonly path: string;
  readonly resolvedPath: string;
  readonly mode: "ro" | "rw";
  readonly delivery: "live" | "synced";
}

export interface SyncOptions {
  /** The mounts to copy back, by `path` as asked or as resolved. Absent: every read-write synced mount. */
  paths?: readonly string[];
  /**
   * What to do with a mount whose host folder changed since it was copied in. `"refuse"` (the
   * default): that mount's status is `"conflict"` and nothing is written. `"overwrite"`: the
   * sandbox's copy wins.
   */
  onConflict?: "refuse" | "overwrite";
}

/** The copy back of one mount. */
export interface MountSyncReport {
  /** The mount's path as asked at create, when this handle knows it; otherwise as resolved. */
  path: string;
  resolvedPath: string;
  /** `"conflict"`: the host folder changed since it was copied in. `"failed"`: try again. Nothing was written in either case. */
  status: "synced" | "conflict" | "failed";
  /** Why, unless `"synced"`. */
  error: string | null;
  /** Regular files copied back. */
  files: number;
  /** Directories, files and symlinks copied back. */
  entries: number;
  /** Bytes of file content copied back. */
  bytes: number;
}

export interface SyncReport {
  /** True when every mount is `"synced"`. */
  ok: boolean;
  /** One entry per mount, in mount order. Mounts are independent: one that failed does not undo another. */
  mounts: MountSyncReport[];
}

export interface DestroyOptions {
  /**
   * `"required"` (the default): the read-write synced mounts are copied back first; when that
   * fails, `destroy` rejects with `SyncFailedError` and the sandbox stays. `"skip"`: destroy
   * without copying back; the changes in the sandbox are gone. No effect without synced mounts.
   */
  sync?: "required" | "skip";
}

export interface SandboxSpec {
  template: string;
  labels?: Labels;
  /** Absent: the server's default. `null`: no TTL. */
  ttlMs?: number | null;
  mounts?: readonly SandboxMountSpec[];
  network?: "disabled" | "unrestricted";
  forwards?: readonly ForwardSpec[];
  user?: { uid: number; gid: number };
  resources?: { vcpu?: number; memoryMb?: number; diskMb?: number; pidsMax?: number; nofile?: number };
  tmpExec?: boolean;
  /** Size of the sandbox's `/tmp` in MiB. Absent: the template's or backend's default. */
  tmpSizeMb?: number;
}

export interface Sandbox {
  readonly id: string;
  /** `path` is what was asked, `resolvedPath` is what the sandbox sees. Empty for `client.sandbox(id)`. */
  readonly mounts: readonly SandboxMount[];
  /** The sandbox as the server sees it, with fresh forward counters. */
  info(): Promise<SandboxInfo>;
  /** Returns at once. Throws InvalidSpecError for a malformed spec, before anything starts; never otherwise. */
  spawn(spec: SpawnOptions): ProcessHandle;
  /** Rejects only with InvalidSpecError. Every other failure is in the outcome. */
  exec(spec: ExecOptions): Promise<ExecOutput>;
  /** After a client restart: serve the sandbox's existing forwards with these targets. */
  serveForwards(forwards: readonly ForwardSpec[]): Promise<void>;
  setTtl(ttlMs: number | null): Promise<void>;
  /** Renews the TTL on an interval until the returned function is called. */
  keepAlive(ttlMs: number): () => void;
  /**
   * Copies synced mounts back to the host while the sandbox runs. Resolves with one status per
   * mount, also when a mount is in conflict or failed: check `ok`. Rejects with
   * `SandcrabError` `"UNSUPPORTED_FEATURE"` (nothing sent) on a server without the feature
   * `sync`, with `ServerError` `"CONFLICT"` while another sync of this sandbox runs, and with
   * `ConnectionLostError` when the server lost the sandbox (the copy may have happened).
   */
  sync(o?: SyncOptions): Promise<SyncReport>;
  /**
   * False: it was already gone. With read-write synced mounts it copies them back first;
   * when that fails it rejects with `SyncFailedError` and the sandbox stays until its TTL.
   */
  destroy(o?: DestroyOptions): Promise<boolean>;
}

const MAX_LABELS = 16;
const MAX_MOUNTS = 16;
const MAX_IGNORE_PATTERNS = 256;
const MAX_IGNORE_PATTERN_BYTES = 1024;
const LABEL_KEY = /^[a-z0-9][a-z0-9._-]{0,62}$/;

/** Throws `InvalidSpecError`; returns a plain copy. */
export function validateLabels(labels: Labels): Record<string, string> {
  if (labels === null || typeof labels !== "object" || Array.isArray(labels)) throw new InvalidSpecError("`labels` must be an object of strings");
  const entries = Object.entries(labels);
  if (entries.length > MAX_LABELS) throw new InvalidSpecError(`at most ${MAX_LABELS} labels`);
  for (const [k, v] of entries) {
    if (!LABEL_KEY.test(k) || k.startsWith("sandcrab.")) throw new InvalidSpecError(`invalid label key ${JSON.stringify(k)}`);
    if (typeof v !== "string" || Buffer.byteLength(v, "utf8") > 256) throw new InvalidSpecError(`the value of label ${k} must be a string of at most 256 bytes`);
  }
  return Object.fromEntries(entries);
}

function ttlSecs(ttlMs: number | null): number | null {
  if (ttlMs === null) return null;
  if (typeof ttlMs !== "number" || !Number.isFinite(ttlMs) || ttlMs <= 0) throw new InvalidSpecError("`ttlMs` must be a positive number, or null for no TTL");
  return Math.ceil(ttlMs / 1000);
}

function positiveInt(v: unknown, name: string): number {
  if (typeof v !== "number" || !Number.isSafeInteger(v) || v < 1) throw new InvalidSpecError(`\`${name}\` must be a positive integer`);
  return v;
}

type ResolvedMount = SandboxMount & { ignore: string[] };

function checkIgnore(m: SandboxMountSpec, synced: boolean): string[] {
  if (m.ignore === undefined) return [];
  if (!Array.isArray(m.ignore)) throw new InvalidSpecError(`\`ignore\` of mount ${m.path} must be an array of strings`);
  if (m.ignore.length === 0) return [];
  if (!synced) throw new InvalidSpecError(`\`ignore\` of mount ${m.path} needs \`delivery: "synced"\``);
  if (m.ignore.length > MAX_IGNORE_PATTERNS) throw new InvalidSpecError(`at most ${MAX_IGNORE_PATTERNS} ignore patterns per mount`);
  for (const pattern of m.ignore as readonly unknown[]) {
    if (typeof pattern !== "string" || pattern === "" || pattern.startsWith("/") || pattern.includes("\0") || Buffer.byteLength(pattern, "utf8") > MAX_IGNORE_PATTERN_BYTES) {
      throw new InvalidSpecError(`an ignore pattern of mount ${m.path} must be a non-empty relative pattern of at most ${MAX_IGNORE_PATTERN_BYTES} bytes`);
    }
  }
  return [...m.ignore];
}

/** The wire form. `delivery` and `ignore` stay off the wire at their defaults: a 1.0 server rejects fields it does not know. */
function wireMount(m: ResolvedMount): MountSpec {
  const out: MountSpec = { path: m.resolvedPath, mode: m.mode };
  if (m.delivery === "synced") out.delivery = "synced";
  if (m.ignore.length > 0) out.ignore = m.ignore;
  return out;
}

function unsupported(client: ClientImpl, feature: string, what: string): void {
  const missing = client._missingFeature(feature);
  if (missing !== null) throw new SandcrabError("UNSUPPORTED_FEATURE", `${what}: ${missing}`);
}

async function prepareCreate(spec: SandboxSpec): Promise<{ params: SandboxCreate; mounts: ResolvedMount[] }> {
  if (spec === null || typeof spec !== "object") throw new InvalidSpecError("a sandbox spec must be an object");
  if (typeof spec.template !== "string" || spec.template === "") throw new InvalidSpecError("`template` must be a non-empty string");
  const params: SandboxCreate = { template: spec.template };
  if (spec.labels !== undefined) params.labels = validateLabels(spec.labels);
  if (spec.ttlMs !== undefined) params.ttl_secs = ttlSecs(spec.ttlMs);
  if (spec.network !== undefined) {
    if (spec.network !== "disabled" && spec.network !== "unrestricted") throw new InvalidSpecError('`network` must be "disabled" or "unrestricted"');
    params.network = spec.network;
  }
  if (spec.user !== undefined) {
    const { uid, gid } = spec.user ?? {};
    if (!Number.isSafeInteger(uid) || uid < 0 || !Number.isSafeInteger(gid) || gid < 0) throw new InvalidSpecError("`user` needs a non-negative integer uid and gid");
    params.user = `${uid}:${gid}`;
  }
  if (spec.resources !== undefined) {
    const r = spec.resources ?? {};
    params.resources = {};
    if (r.vcpu !== undefined) params.resources.vcpu = positiveInt(r.vcpu, "resources.vcpu");
    if (r.memoryMb !== undefined) params.resources.memory_mb = positiveInt(r.memoryMb, "resources.memoryMb");
    if (r.diskMb !== undefined) params.resources.disk_mb = positiveInt(r.diskMb, "resources.diskMb");
    if (r.pidsMax !== undefined) params.resources.pids_max = positiveInt(r.pidsMax, "resources.pidsMax");
    if (r.nofile !== undefined) params.resources.nofile = positiveInt(r.nofile, "resources.nofile");
  }
  if (spec.tmpExec !== undefined) {
    if (typeof spec.tmpExec !== "boolean") throw new InvalidSpecError("`tmpExec` must be a boolean");
    params.tmp_exec = spec.tmpExec;
  }
  if (spec.tmpSizeMb !== undefined) params.tmp_size_mb = positiveInt(spec.tmpSizeMb, "tmpSizeMb");
  if (spec.forwards !== undefined && spec.forwards.length > 0) {
    validateForwards(spec.forwards);
    params.forwards = spec.forwards.map((f) => (f.maxConnections === undefined ? { guest_port: f.guestPort } : { guest_port: f.guestPort, max_connections: f.maxConnections }));
  }
  const mounts: ResolvedMount[] = [];
  if (spec.mounts !== undefined) {
    if (!Array.isArray(spec.mounts)) throw new InvalidSpecError("`mounts` must be an array");
    if (spec.mounts.length > MAX_MOUNTS) throw new InvalidSpecError(`at most ${MAX_MOUNTS} mounts per sandbox`);
    for (const m of spec.mounts as readonly SandboxMountSpec[]) {
      if (m === null || typeof m !== "object" || typeof m.path !== "string" || !path.isAbsolute(m.path) || m.path.includes("\0")) {
        throw new InvalidSpecError("a mount needs an absolute `path`");
      }
      if (m.mode !== "ro" && m.mode !== "rw") throw new InvalidSpecError(`the mode of mount ${m.path} must be "ro" or "rw"`);
      if (m.delivery !== undefined && m.delivery !== "live" && m.delivery !== "synced") throw new InvalidSpecError(`the delivery of mount ${m.path} must be "live" or "synced"`);
      const delivery = m.delivery ?? "live";
      const ignore = checkIgnore(m, delivery === "synced");
      let resolvedPath: string;
      try {
        resolvedPath = await realpath(m.path);
      } catch {
        throw new InvalidSpecError(`mount path does not exist: ${m.path}`);
      }
      mounts.push({ path: m.path, resolvedPath, mode: m.mode, delivery, ignore });
    }
    if (mounts.length > 0) params.mounts = mounts.map(wireMount);
  }
  return { params, mounts };
}

export async function createSandbox(client: ClientImpl, spec: SandboxSpec, signal?: AbortSignal): Promise<Sandbox> {
  const { params, mounts: resolved } = await prepareCreate(spec);
  const mounts: SandboxMount[] = resolved.map(({ path, resolvedPath, mode, delivery }) => ({ path, resolvedPath, mode, delivery }));
  const synced = mounts.some((m) => m.delivery === "synced");
  for (const [feature, used] of [["mounts", mounts.length > 0], ["sync", synced], ["forwards", (spec.forwards?.length ?? 0) > 0]] as const) {
    const missing = used ? client._missingFeature(feature) : null;
    if (missing !== null) throw new SandcrabError("UNSUPPORTED_FEATURE", feature === "sync" ? `a mount with \`delivery: "synced"\` cannot be served: ${missing}` : missing);
  }
  if (signal?.aborted) throw new AbortedError();
  let sandbox: SandboxImpl | undefined;
  let aborted = false;
  const request = client._request("sandbox.create", params, {
    // In the tick the answer is read: a forwarded connection may be announced in the very next frame.
    onResult: (info) => {
      if (aborted) {
        // Nothing ran in it: there is nothing to copy back.
        const destroy: SandboxDestroyParams = synced ? { sandbox_id: info.sandbox_id, sync: "skip" } : { sandbox_id: info.sandbox_id };
        client._request("sandbox.destroy", destroy).catch(() => {});
        return;
      }
      if (spec.forwards && spec.forwards.length > 0) client._forwards.set(info.sandbox_id, spec.forwards);
      sandbox = new SandboxImpl(client, info.sandbox_id, mounts);
    },
  });
  if (!signal) {
    await request;
    return sandbox as SandboxImpl;
  }
  return new Promise<Sandbox>((resolve, reject) => {
    const onAbort = (): void => {
      // The create may still succeed on the server; its answer then destroys the sandbox.
      aborted = true;
      reject(new AbortedError());
    };
    signal.addEventListener("abort", onAbort, { once: true });
    request.then(
      () => {
        signal.removeEventListener("abort", onAbort);
        if (!aborted) resolve(sandbox as SandboxImpl);
      },
      (e: unknown) => {
        signal.removeEventListener("abort", onAbort);
        if (!aborted) reject(e as Error);
      },
    );
  });
}

export class SandboxImpl implements Sandbox {
  readonly id: string;
  readonly mounts: readonly SandboxMount[];
  readonly #client: ClientImpl;

  constructor(client: ClientImpl, id: string, mounts: readonly SandboxMount[]) {
    this.#client = client;
    this.id = id;
    this.mounts = mounts;
  }

  info(): Promise<SandboxInfo> {
    return this.#client._request("sandbox.get", { sandbox_id: this.id }, { idempotent: true });
  }

  spawn(spec: SpawnOptions): ProcessHandle {
    return spawnProcess(this.#client, this.id, spec);
  }

  exec(spec: ExecOptions): Promise<ExecOutput> {
    return exec(this.#client, this.id, spec);
  }

  async serveForwards(forwards: readonly ForwardSpec[]): Promise<void> {
    validateForwards(forwards);
    this.#client._forwards.set(this.id, forwards);
    await this.#client._request("forward.serve", { sandbox_id: this.id });
  }

  async setTtl(ttlMs: number | null): Promise<void> {
    await this.#client._request("sandbox.set_ttl", { sandbox_id: this.id, ttl_secs: ttlSecs(ttlMs) });
  }

  keepAlive(ttlMs: number): () => void {
    if (ttlSecs(ttlMs) === null) throw new InvalidSpecError("`keepAlive` needs a TTL");
    const renew = (): void => {
      this.setTtl(ttlMs).catch(() => {});
    };
    renew();
    const timer = setInterval(renew, Math.max(250, ttlMs / 3));
    timer.unref();
    return () => clearInterval(timer);
  }

  async #wirePath(p: unknown): Promise<string> {
    if (typeof p !== "string" || !path.isAbsolute(p) || p.includes("\0")) throw new InvalidSpecError("a path of `sync` must be the absolute path of a mount");
    const known = this.mounts.find((m) => m.path === p || m.resolvedPath === p);
    if (known) return known.resolvedPath;
    // A handle from `client.sandbox(id)` knows no mounts: resolve as create did, or send it as it is.
    return realpath(p).catch(() => p);
  }

  async sync(o: SyncOptions = {}): Promise<SyncReport> {
    if (o === null || typeof o !== "object") throw new InvalidSpecError("the options of `sync` must be an object");
    const params: SandboxSyncParams = { sandbox_id: this.id };
    if (o.paths !== undefined) {
      if (!Array.isArray(o.paths) || o.paths.length === 0) throw new InvalidSpecError("`paths` must be a non-empty array of mount paths; leave it out for every read-write synced mount");
      params.paths = [];
      for (const p of o.paths as readonly unknown[]) params.paths.push(await this.#wirePath(p));
    }
    if (o.onConflict !== undefined) {
      if (o.onConflict !== "refuse" && o.onConflict !== "overwrite") throw new InvalidSpecError('`onConflict` must be "refuse" or "overwrite"');
      if (o.onConflict === "overwrite") params.on_conflict = "overwrite";
    }
    unsupported(this.#client, "sync", "`sandbox.sync` cannot be served");
    const r = await this.#client._request("sandbox.sync", params);
    const mounts = (r.mounts ?? []).map((m): MountSyncReport => ({
      path: this.mounts.find((known) => known.resolvedPath === m.path)?.path ?? m.path,
      resolvedPath: m.path,
      status: m.status,
      error: m.error ?? null,
      files: m.files,
      entries: m.entries,
      bytes: m.bytes,
    }));
    return { ok: mounts.every((m) => m.status === "synced"), mounts };
  }

  async destroy(o: DestroyOptions = {}): Promise<boolean> {
    const sync = o?.sync;
    if (sync !== undefined && sync !== "required" && sync !== "skip") throw new InvalidSpecError('`sync` must be "required" or "skip"');
    const params: SandboxDestroyParams = { sandbox_id: this.id };
    // `required` is the default and stays off the wire. `skip` goes only to a server that knows
    // it: one without the feature `sync` has no synced mounts, so there is nothing to skip.
    if (sync === "skip" && this.#client._missingFeature("sync") === null) params.sync = "skip";
    const r = await this.#client._request("sandbox.destroy", params);
    this.#client._forwards.drop(this.id);
    return r.destroyed;
  }
}
