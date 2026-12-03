// Setup of the vercel e2e (`vercel.test.ts`): a real `sandcrab server` on the vercel backend,
// against one of two providers.
//
// - **fake** (CI, no credentials, no network beyond loopback): `SANDCRAB_VERCEL_FAKE` is the
//   `fake-vercel-provider` binary (an example of `sandcrab-backend-vercel`) and
//   `SANDCRAB_VERCEL_FAKE_CRABD` a `crabd` built for this host. Every sandbox is a real `crabd`
//   in the fake's process with its own directory tree, so a copy in and a copy back are real
//   copies. Programs run on this host: a test reaches the sandbox's files through `cwd` and
//   relative paths only.
// - **live** (on demand, costs money): `SANDCRAB_VERCEL_E2E=1` with `SANDCRAB_VERCEL_TOKEN`,
//   `SANDCRAB_VERCEL_TEAM_ID`, `SANDCRAB_VERCEL_PROJECT_ID`, `SANDCRAB_VERCEL_CRABD` (a static
//   linux/amd64 `crabd`) and `SANDCRAB_VERCEL_CRABD_SHA256`, the variables of the Rust live
//   e2e. Optional: `SANDCRAB_VERCEL_IMAGE`, `SANDCRAB_VERCEL_MAX_SESSION_SECS`. The fake wins
//   when both are set.
//
// Both need `SANDCRAB_BIN`. Neither needs Docker, a template image or a pin. Without a
// provider the suite skips; `SANDCRAB_VERCEL_REQUIRED=1` (CI) makes that an error instead.
//
// Live hygiene: the server's instance id is set to `e2e0…`, so its sandboxes are named
// `sc-e2e0…` like those of the Rust live e2e and its `zz_cleanup_by_prefix` removes whatever
// a killed run left. The default TTL is 15 minutes, so the provider ends them anyway.

import { spawn } from "node:child_process";
import type { ChildProcess } from "node:child_process";
import { createHash, randomBytes } from "node:crypto";
import { chmodSync, mkdirSync, mkdtempSync, readFileSync, realpathSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";

import { BIN, deadline, TestServer } from "./harness.ts";

const FAKE = process.env.SANDCRAB_VERCEL_FAKE ?? "";
const FAKE_CRABD = process.env.SANDCRAB_VERCEL_FAKE_CRABD ?? "";
const LIVE = process.env.SANDCRAB_VERCEL_E2E === "1";
const LIVE_VARS = ["SANDCRAB_VERCEL_TOKEN", "SANDCRAB_VERCEL_TEAM_ID", "SANDCRAB_VERCEL_PROJECT_ID", "SANDCRAB_VERCEL_CRABD", "SANDCRAB_VERCEL_CRABD_SHA256"];

export type Provider = "fake" | "live";
export const PROVIDER: Provider | null = FAKE !== "" ? "fake" : LIVE ? "live" : null;

/** `{ skip }` for the vercel suite: the reason it cannot run here, or false. */
export const VERCEL_SKIP: string | false = ((): string | false => {
  if (BIN === "") return "SANDCRAB_BIN is not set: no sandcrab binary to test against";
  if (PROVIDER === null) return "neither SANDCRAB_VERCEL_FAKE (the fake provider binary) nor SANDCRAB_VERCEL_E2E=1 (the real provider) is set";
  if (PROVIDER === "fake") return FAKE_CRABD === "" ? "SANDCRAB_VERCEL_FAKE_CRABD is not set: the fake provider needs a crabd built for this host" : false;
  const missing = LIVE_VARS.filter((v) => !process.env[v]);
  return missing.length > 0 ? `SANDCRAB_VERCEL_E2E=1 needs ${missing.join(", ")}` : false;
})();

if (VERCEL_SKIP !== false && process.env.SANDCRAB_VERCEL_REQUIRED === "1") throw new Error(`SANDCRAB_VERCEL_REQUIRED=1, but the vercel e2e cannot run: ${VERCEL_SKIP}`);

/** The template every sandbox uses; `[vercel.images]` maps it to an image. */
export const VERCEL_TEMPLATE = "base";
/** How long the server takes to give a dead sandbox up: the reconnect budget, then one question to the provider. */
export const LOSS_MS = PROVIDER === "live" ? 180_000 : 30_000;

// The image the Rust live e2e pins (`crates/sandcrab-backend-vercel/tests/vercel_e2e.rs`).
const MANAGED_IMAGE = "vercel/sandbox/universal@sha256:ab5c366dfa74a8f0b32686114c4abaf24b5870ff6a1edb4ccb174eae85a556cd";
const FAKE_IMAGE = "team/sandcrab-base@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

interface Api {
  base: string;
  token: string;
  teamId: string;
  projectId: string;
}

/** Starts the fake provider and reads the one line it prints. It stops when this process dies (its stdin closes). */
async function startFake(guestRoot: string): Promise<{ child: ChildProcess; api: Api }> {
  const child = spawn(FAKE, ["--crabd", FAKE_CRABD, "--guest-root", guestRoot], { stdio: ["pipe", "pipe", "inherit"] });
  child.stdin?.on("error", () => {});
  process.on("exit", () => child.kill("SIGKILL"));
  const line = new Promise<string>((resolve, reject) => {
    let buf = "";
    child.stdout?.on("data", (chunk: Buffer) => {
      buf += chunk.toString("utf8");
      const nl = buf.indexOf("\n");
      if (nl >= 0) resolve(buf.slice(0, nl));
    });
    child.once("error", reject);
    child.once("exit", (code) => reject(new Error(`the fake provider exited at start (code ${String(code)})`)));
  });
  try {
    const hello = JSON.parse(await deadline(line, 20_000, "the fake provider's first line")) as { api_base: string; token: string; team_id: string; project_id: string };
    return { child, api: { base: hello.api_base, token: hello.token, teamId: hello.team_id, projectId: hello.project_id } };
  } catch (e) {
    child.kill("SIGKILL");
    throw e;
  }
}

function sha256(file: string): string {
  return createHash("sha256").update(readFileSync(file)).digest("hex");
}

/** A server on the vercel backend, its provider, and two mount roots: `rwRoot` (rw) and `roRoot` (ro). */
export class VercelEnv {
  readonly server: TestServer;
  readonly rwRoot: string;
  readonly roRoot: string;
  readonly #base: string;
  readonly #api: Api;
  readonly #fake: ChildProcess | undefined;
  readonly #guestRoot: string | undefined;

  private constructor(server: TestServer, base: string, api: Api, fake?: ChildProcess, guestRoot?: string) {
    this.server = server;
    this.#base = base;
    this.rwRoot = path.join(base, "rw-root");
    this.roRoot = path.join(base, "ro-root");
    this.#api = api;
    this.#fake = fake;
    this.#guestRoot = guestRoot;
  }

  static async start(): Promise<VercelEnv> {
    // Resolved: a mount path must be free of symlinks (on macOS /tmp is one).
    const base = realpathSync(mkdtempSync(path.join(process.env.SANDCRAB_E2E_DATA ?? process.cwd(), ".e2e-vercel-")));
    for (const d of ["rw-root", "ro-root"]) mkdirSync(path.join(base, d));
    const dir = mkdtempSync(path.join(tmpdir(), "scts-"));
    const env: Record<string, string> = {};
    let fake: ChildProcess | undefined;
    let guestRoot: string | undefined;
    let api: Api;
    let table: string[];
    if (PROVIDER === "fake") {
      guestRoot = mkdtempSync(path.join(tmpdir(), "scts-guests-"));
      ({ child: fake, api } = await startFake(guestRoot));
      const token = path.join(dir, "token");
      writeFileSync(token, `${api.token}\n`, { mode: 0o600 });
      chmodSync(token, 0o600);
      // Upload mode with a stand-in: the fake only checks that a `crabd` was uploaded.
      const crabd = path.join(dir, "stand-in-crabd");
      writeFileSync(crabd, "stand-in for a static crabd\n");
      table = [
        `token_file = ${JSON.stringify(token)}`,
        `api_base = ${JSON.stringify(api.base)}`,
        // A dead sandbox is given up after 1 s, not 30. Only accepted with a loopback api_base.
        "reconnect_budget_secs = 1",
        `crabd_path = ${JSON.stringify(crabd)}`,
        `crabd_sha256 = "${sha256(crabd)}"`,
        `[vercel.images]\n${VERCEL_TEMPLATE} = "${FAKE_IMAGE}"`,
      ];
    } else {
      const need = (name: string): string => process.env[name] ?? "";
      // Named like the Rust live e2e's sandboxes, for its cleanup (see the header).
      mkdirSync(path.join(dir, "state"), { recursive: true });
      writeFileSync(path.join(dir, "state", "vercel-instance-id"), `e2e0${randomBytes(6).toString("hex")}\n`, { mode: 0o600 });
      api = { base: process.env.SANDCRAB_VERCEL_API_BASE || "https://api.vercel.com", token: need("SANDCRAB_VERCEL_TOKEN"), teamId: need("SANDCRAB_VERCEL_TEAM_ID"), projectId: need("SANDCRAB_VERCEL_PROJECT_ID") };
      // The token goes to the server through its environment and never to a file.
      env.SANDCRAB_VERCEL_TOKEN = api.token;
      table = [
        ...(process.env.SANDCRAB_VERCEL_API_BASE ? [`api_base = ${JSON.stringify(api.base)}`] : []),
        `max_session_secs = ${Number(process.env.SANDCRAB_VERCEL_MAX_SESSION_SECS ?? 2700)}`,
        `crabd_path = ${JSON.stringify(path.resolve(need("SANDCRAB_VERCEL_CRABD")))}`,
        `crabd_sha256 = "${need("SANDCRAB_VERCEL_CRABD_SHA256")}"`,
        `[vercel.images]\n${VERCEL_TEMPLATE} = "${process.env.SANDCRAB_VERCEL_IMAGE || MANAGED_IMAGE}"`,
      ];
    }
    // A short default TTL: whatever a failed run leaves behind ends by itself.
    const configToml = ["[limits]", "default_ttl_secs = 900", "", "[vercel]", `team_id = ${JSON.stringify(api.teamId)}`, `project_id = ${JSON.stringify(api.projectId)}`, 'crabd = "upload"', ...table, ""].join("\n");
    try {
      const server = await TestServer.start({ dir, backend: "vercel", env, configToml, mountRoots: [`${path.join(base, "rw-root")}:rw`, `${path.join(base, "ro-root")}:ro`] });
      return new VercelEnv(server, base, api, fake, guestRoot);
    } catch (e) {
      fake?.kill("SIGKILL");
      throw e;
    }
  }

  async #call(method: string, urlPath: string, query: Record<string, string>): Promise<unknown> {
    const url = `${this.#api.base}${urlPath}?${new URLSearchParams({ ...query, teamId: this.#api.teamId }).toString()}`;
    const res = await fetch(url, { method, headers: { authorization: `Bearer ${this.#api.token}`, "content-type": "application/json" }, signal: AbortSignal.timeout(60_000) });
    // The body may name the sandbox; the URL and the token are never printed.
    if (!res.ok) throw new Error(`provider ${method} ${urlPath.replace(/[^/]+$/, "…")}: HTTP ${res.status}`);
    return res.json();
  }

  /** The provider's name of a sandbox of this server: `sc-<instance id>-<sandbox id>`. */
  providerName(sandboxId: string): string {
    const instance = readFileSync(path.join(this.server.stateDir, "vercel-instance-id"), "utf8").trim();
    return `sc-${instance}-${sandboxId}`;
  }

  /**
   * Ends the sandbox's session at the provider, behind the server's back: what the provider
   * does at its own timeout, or an operator from the dashboard. Every connection to the
   * sandbox drops without a close frame.
   */
  async stopAtProvider(sandboxId: string): Promise<void> {
    const name = this.providerName(sandboxId);
    const got = (await this.#call("GET", `/v2/sandboxes/${encodeURIComponent(name)}`, { projectId: this.#api.projectId, resume: "false" })) as { sandbox?: { currentSessionId?: string } };
    const session = got.sandbox?.currentSessionId;
    if (typeof session !== "string") throw new Error("the provider did not name the sandbox's session");
    await this.#call("POST", `/v2/sandboxes/sessions/${encodeURIComponent(session)}/stop`, {});
  }

  /** Stops the server (which destroys its sandboxes), then the fake, and removes the folders. */
  async close(): Promise<void> {
    await this.server.close();
    if (this.#fake) {
      this.#fake.stdin?.end();
      const exited = new Promise<void>((resolve) => (this.#fake?.exitCode !== null ? resolve() : this.#fake?.once("exit", () => resolve())));
      await deadline(exited, 10_000, "the fake provider's exit").catch(() => this.#fake?.kill("SIGKILL"));
    }
    if (!process.env.SANDCRAB_E2E_KEEP) {
      rmSync(this.#base, { recursive: true, force: true });
      if (this.#guestRoot) rmSync(this.#guestRoot, { recursive: true, force: true });
    }
  }
}
