// node scripts/changelog.mjs: the changelog from one file per pull request (#52). A pull request
// with a notable change adds changes/<issue>-<slug>.md; nobody edits a shared [Unreleased] block,
// so two open pull requests never conflict on the changelog. changes/README.md holds the format
// and the sections, in release order. The format is the same as polvo-bot's (its #415).
//
//   check [--base <ref>] [--release]   every entry parses; CHANGELOG.md gains no lines outside a
//                                      release
//   preview                            prints what the next release would write
//   release <version> [--date YYYY-MM-DD]
//                                      writes `## [<version>] - <date>` above the newest release
//                                      in CHANGELOG.md, deletes the entries, prints the notes for
//                                      the GitHub release
//
// The CHANGELOG.md rule. Compared with the merge base of HEAD and --base (default: origin's
// default branch), working tree included: CHANGELOG.md may gain lines only when the same diff adds
// a release, a `## [<version>] - <date>` heading the base does not have (the release commit,
// which may then also fix older entries), or with --release. A diff that only removes lines
// passes (the move of the [Unreleased] block into changes/). With no base to compare with (a
// shallow clone, or no git), it checks the entries only and says so; a shallow clone with an
// explicit --base is an error, so CI cannot skip the comparison by fetching too little.
//
// One line per problem and exit 1; one summary line when all is well. CHANGELOG_ROOT replaces the
// repository root (tests). Node only, no dependencies.
import { execFileSync } from "node:child_process";
import {
  existsSync,
  readFileSync,
  readdirSync,
  realpathSync,
  statSync,
  unlinkSync,
  writeFileSync,
} from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const NAME_RE = /^\d+-[a-z0-9]+(?:-[a-z0-9]+)*\.md$/;
const VERSION_RE = /^\d+\.\d+\.\d+(?:-[0-9A-Za-z]+(?:\.[0-9A-Za-z]+)*)?$/;
const DATE_RE = /^\d{4}-\d{2}-\d{2}$/;
/** A release's heading in CHANGELOG.md, as `release` writes it (Keep a Changelog). */
const RELEASE_HEADING_RE = /^## \[\d+\.\d+\.\d+\S*\] - \d{4}-\d{2}-\d{2}$/;
const UNRELEASED_RE = /^## \[?Unreleased\]?/im;
const KEYS = new Set(["section", "issues"]);
/** Columns of a bullet's line, the indent included: a last line the issues push past it wraps. */
const WIDTH = 120;
const README = "changes/README.md";

/** `git` in `root`, stdout as text; throws on a non-zero exit. */
function gitIn(root) {
  return (...args) =>
    execFileSync("git", args, { cwd: root, encoding: "utf8", stdio: ["ignore", "pipe", "pipe"] });
}

/** The section names, in release order: the backticked names listed under `## Sections`. */
export function readSections(readme) {
  const lines = readme.replace(/\r\n/g, "\n").split("\n");
  const start = lines.findIndex((l) => /^## Sections\s*$/.test(l));
  const names = [];
  if (start !== -1) {
    for (const line of lines.slice(start + 1)) {
      if (line.startsWith("## ")) break;
      const m = /^- `([^`]+)`/.exec(line);
      if (m) names.push(m[1]);
    }
  }
  if (names.length === 0)
    throw new Error(`${README} lists no sections (\`- \`Name\`\` under ## Sections)`);
  return names;
}

/** One entry's text: `{ entry: { section, issues, body }, errors: [] }`, or `entry: null`. */
export function parseFragment(text, sections) {
  const lines = text.replace(/\r\n/g, "\n").split("\n");
  if (lines[0] !== "---") return fail("starts with a `---` front matter (see changes/README.md)");
  const end = lines.indexOf("---", 1);
  if (end === -1) return fail("the front matter never ends (a line `---`)");

  const errors = [];
  const seen = new Map();
  for (const raw of lines.slice(1, end)) {
    const line = raw.replace(/\s+#(\s.*)?$/, "").trim(); // a `# comment` after whitespace
    if (line === "") continue;
    const m = /^([A-Za-z_]+):\s*(.*)$/.exec(line);
    if (!m) {
      errors.push(`front matter line ${JSON.stringify(raw)} is not \`key: value\``);
      continue;
    }
    const [, key, value] = m;
    if (!KEYS.has(key)) errors.push(`unknown key \`${key}\` (only section, issues)`);
    else if (seen.has(key)) errors.push(`\`${key}\` twice`);
    else seen.set(key, value);
  }

  const section = seen.get("section");
  if (section === undefined || section === "") errors.push("no `section`");
  else if (!sections.includes(section)) {
    errors.push(`section ${JSON.stringify(section)} is not one of: ${sections.join(", ")}`);
  }

  const issues = parseIssues(seen.get("issues"), errors);

  const bodyLines = lines.slice(end + 1).map((l) => l.trimEnd());
  while (bodyLines.length > 0 && bodyLines[0] === "") bodyLines.shift();
  while (bodyLines.length > 0 && bodyLines.at(-1) === "") bodyLines.pop();
  const body = bodyLines.join("\n");
  if (body === "") errors.push("no text after the front matter");
  else {
    if (bodyLines.includes("")) errors.push("the text is one paragraph: no blank line in it");
    // The bullet's `- ` or indent adds two columns, and CHANGELOG.md keeps to WIDTH.
    bodyLines.forEach((l, i) => {
      if (l.length > WIDTH - 2) {
        errors.push(`text line ${i + 1} is ${l.length} characters (at most ${WIDTH - 2})`);
      }
    });
    if (/^([-*+] |#)/.test(bodyLines[0])) {
      errors.push("write the text without the leading `- ` or `#`: the release adds the bullet");
    }
    for (const n of issues) {
      // The whole number only: issues [2] and a text naming (#24) is no repeat.
      if (new RegExp(`#${n}(?!\\d)`).test(body)) {
        errors.push(`(#${n}) is in the text and in \`issues\`: keep one`);
      }
    }
  }
  return errors.length > 0 ? { entry: null, errors } : { entry: { section, issues, body }, errors };

  function fail(why) {
    return { entry: null, errors: [why] };
  }
}

/** `[24, #17]` -> [24, 17]; an absent or empty value -> []. */
function parseIssues(value, errors) {
  if (value === undefined || value === "" || value === "[]") return [];
  const m = /^\[(.*)\]$/.exec(value);
  const items = m ? m[1].split(",").map((s) => s.trim()) : null;
  if (!items || items.some((s) => !/^#?[1-9]\d*$/.test(s))) {
    errors.push(`issues ${JSON.stringify(value)} is not a list of numbers, such as [24] or [15, 17]`);
    return [];
  }
  const out = [];
  for (const s of items) {
    const n = Number(s.replace("#", ""));
    if (out.includes(n)) errors.push(`issues names #${n} twice`);
    else out.push(n);
  }
  return out;
}

/** An entry as a CHANGELOG.md bullet: `- ` then the text, issues before its final full stop. */
export function renderEntry({ body, issues }) {
  let text = body;
  if (issues.length > 0) {
    const ref = `(${issues.map((n) => `#${n}`).join(", ")})`;
    text = /[.!?]$/.test(text) ? `${text.slice(0, -1)} ${ref}${text.slice(-1)}` : `${text} ${ref}`;
  }
  const lines = text.split("\n").map((l, i) => `${i === 0 ? "- " : "  "}${l}`);
  // Only the last line can have grown; wrap it at its last space that fits.
  let last = lines.pop();
  while (last.length > WIDTH) {
    const cut = last.lastIndexOf(" ", WIDTH);
    if (cut <= 2) break; // one long word: leave it
    lines.push(last.slice(0, cut));
    last = `  ${last.slice(cut + 1)}`;
  }
  lines.push(last);
  return lines.join("\n");
}

/** The entries in changes/: `{ entries: [{ file, section, issues, body }], sections, errors }`. */
export function readEntries(root) {
  const dir = path.join(root, "changes");
  const readmePath = path.join(root, README);
  if (!existsSync(readmePath)) {
    return { entries: [], sections: [], errors: [`${README} is missing: it lists the sections`] };
  }
  let sections;
  try {
    sections = readSections(readFileSync(readmePath, "utf8"));
  } catch (err) {
    return { entries: [], sections: [], errors: [err.message] };
  }
  const entries = [];
  const errors = [];
  for (const name of readdirSync(dir).sort(byNumber)) {
    if (name === "README.md") continue;
    const rel = `changes/${name}`;
    if (!NAME_RE.test(name) || !statSync(path.join(dir, name)).isFile()) {
      errors.push(`${rel}: name it <issue>-<short-slug>.md (lower case, words joined by -)`);
      continue;
    }
    const { entry, errors: own } = parseFragment(
      readFileSync(path.join(dir, name), "utf8"),
      sections,
    );
    if (entry) entries.push({ file: rel, ...entry });
    else errors.push(...own.map((e) => `${rel}: ${e}`));
  }
  return { entries, sections, errors };
}

/** File names by their leading number, then by name: `9-a` before `10-a`. */
function byNumber(a, b) {
  const na = Number.parseInt(a, 10);
  const nb = Number.parseInt(b, 10);
  if (na !== nb && !Number.isNaN(na) && !Number.isNaN(nb)) return na - nb;
  return a < b ? -1 : a > b ? 1 : 0;
}

/**
 * The release notes of these entries: one `### Section` per used section, in list order, its
 * bullets right under the heading and a blank line between sections (CHANGELOG.md's style).
 */
function notesOf(entries, sections) {
  const parts = [];
  for (const section of sections) {
    const own = entries.filter((e) => e.section === section);
    if (own.length === 0) continue;
    parts.push(`### ${section}\n${own.map(renderEntry).join("\n")}\n`);
  }
  return parts.join("\n");
}

/** What the next release would write ("" with no entries). Throws on a bad entry. */
export function preview({ root }) {
  const { entries, sections, errors } = readEntries(root);
  if (errors.length > 0) throw new Error(errors.join("\n"));
  return notesOf(entries, sections);
}

/**
 * Writes `## [<version>] - <date>` and the entries above the newest release in CHANGELOG.md,
 * deletes the entry files, and returns the notes. Checks everything before it changes anything.
 */
export function release({ root, version, date }) {
  if (!VERSION_RE.test(version ?? "")) {
    throw new Error(`version ${JSON.stringify(version)} is not X.Y.Z or X.Y.Z-pre (no leading v)`);
  }
  if (!isDate(date)) throw new Error(`date ${JSON.stringify(date)} is not a YYYY-MM-DD day`);
  const { entries, sections, errors } = readEntries(root);
  if (errors.length > 0) throw new Error(errors.join("\n"));
  if (entries.length === 0) throw new Error("no entries in changes/: nothing to release");
  const file = path.join(root, "CHANGELOG.md");
  const text = readFileSync(file, "utf8");
  if (UNRELEASED_RE.test(text)) {
    throw new Error("CHANGELOG.md still has an [Unreleased] block: move its entries to changes/");
  }
  if (text.includes(`\n## [${version}]`) || text.startsWith(`## [${version}]`)) {
    throw new Error(`${version} is already in CHANGELOG.md`);
  }
  const notes = notesOf(entries, sections);
  const block = `## [${version}] - ${date}\n\n${notes}\n`;
  const at = text.search(/^## /m);
  const next =
    at === -1 ? `${text.trimEnd()}\n\n${block}` : text.slice(0, at) + block + text.slice(at);
  writeFileSync(file, next.replace(/\n+$/, "\n"));
  for (const e of entries) unlinkSync(path.join(root, e.file));
  return notes;
}

function isDate(s) {
  if (!DATE_RE.test(s ?? "")) return false;
  const d = new Date(`${s}T00:00:00Z`);
  return !Number.isNaN(d.getTime()) && d.toISOString().slice(0, 10) === s;
}

/**
 * The refusal for a CHANGELOG.md diff (`git diff` output), or null. `baseText` is the base's
 * CHANGELOG.md, to tell a new release heading from one already released.
 */
export function changelogRefusal({ diff, baseText, release: isRelease = false }) {
  const added = diff
    .split("\n")
    .filter((l) => l.startsWith("+") && !l.startsWith("+++"))
    .map((l) => l.slice(1));
  if (added.length === 0 || isRelease) return null;
  const released = new Set(baseText.split("\n"));
  if (added.some((l) => RELEASE_HEADING_RE.test(l) && !released.has(l))) return null;
  const words = added.filter((l) => l.trim() !== "");
  const shown = words.slice(0, 3).map((l) => `  + ${l}`);
  if (words.length > 3) shown.push(`  (and ${words.length - 3} more)`);
  return [
    "CHANGELOG.md gains lines outside a release. Put the entry in changes/<issue>-<short-slug>.md",
    "instead (see changes/README.md); CHANGELOG.md changes only by `node scripts/changelog.mjs release`.",
    ...shown,
  ].join("\n");
}

/** A path with its symlinks resolved; as given (made absolute) when it does not exist. */
function realPath(p) {
  try {
    return realpathSync(p);
  } catch {
    return path.resolve(p);
  }
}

/** origin's default branch: `origin/HEAD` when it is set, else `main`. */
function defaultBranch(git) {
  try {
    return git("symbolic-ref", "--short", "refs/remotes/origin/HEAD").trim().replace(/^origin\//, "");
  } catch {
    return "main";
  }
}

/** The ref to compare with: `{ ref, label }`, or `{ why }` when there is none here. */
function baseOf(root, base, git) {
  let top;
  try {
    top = git("rev-parse", "--show-toplevel").trim();
  } catch {
    return { why: "not a git checkout" };
  }
  // realpath: git prints the real path, and a root reached through a symlink (macOS's tmpdir
  // under /var, which is /private/var) is still this checkout.
  if (realPath(top) !== realPath(root)) return { why: "not a git checkout" };
  if (git("rev-parse", "--is-shallow-repository").trim() === "true") {
    // An explicit --base (CI) must compare; only the default may fall back to the entries.
    if (base) {
      return { error: `--base ${base}: a shallow clone has no history to compare with (fetch-depth: 0)` };
    }
    return { why: "a shallow clone has no base (fetch the history, or pass --base in one that has it)" };
  }
  if (base) return { ref: base, label: base };
  const name = defaultBranch(git);
  const ref = `refs/remotes/origin/${name}`;
  try {
    git("rev-parse", "--verify", "--quiet", ref);
  } catch {
    return { why: `origin/${name} is not fetched (pass --base)` };
  }
  return { ref, label: `origin/${name}` };
}

/**
 * Checks changes/ and, when a base is at hand, CHANGELOG.md against it. `base`: a ref, undefined
 * for the default branch, null to skip the comparison. Returns `{ entries, errors, note }`.
 */
export function check({ root, base, release: isRelease = false, git = gitIn(root) }) {
  const { entries, errors } = readEntries(root);
  const changelog = path.join(root, "CHANGELOG.md");
  if (existsSync(changelog) && UNRELEASED_RE.test(readFileSync(changelog, "utf8"))) {
    errors.push("CHANGELOG.md has an [Unreleased] block: its entries belong in changes/");
  }
  const found = base === null ? { why: "no base asked for" } : baseOf(root, base, git);
  if (found.error) {
    errors.push(found.error);
    return { entries: entries.length, errors, note: "" };
  }
  if (!found.ref)
    return { entries: entries.length, errors, note: `CHANGELOG.md not compared: ${found.why}` };
  let mergeBase;
  try {
    mergeBase = git("merge-base", "HEAD", found.ref).trim();
  } catch (err) {
    errors.push(`cannot compare with ${found.label}: ${firstLine(err)}`);
    return { entries: entries.length, errors, note: "" };
  }
  const diff = git("diff", "--unified=0", "--no-color", mergeBase, "--", "CHANGELOG.md");
  let baseText = "";
  try {
    baseText = git("show", `${mergeBase}:CHANGELOG.md`);
  } catch {
    // ignore: no CHANGELOG.md at the base, so every heading is new
  }
  const refusal = changelogRefusal({ diff, baseText, release: isRelease });
  if (refusal) errors.push(refusal);
  return { entries: entries.length, errors, note: `CHANGELOG.md compared with ${found.label}` };
}

function firstLine(err) {
  const text = String(err?.stderr || err?.message || err);
  return text.trim().split("\n")[0];
}

function today() {
  const d = new Date();
  const pad = (n) => String(n).padStart(2, "0");
  return `${d.getFullYear()}-${pad(d.getMonth() + 1)}-${pad(d.getDate())}`;
}

const USAGE = `usage: node scripts/changelog.mjs check [--base <ref>] [--release]
       node scripts/changelog.mjs preview
       node scripts/changelog.mjs release <version> [--date YYYY-MM-DD]
`;

/** argv after the command: flags with a value, boolean flags, and the rest. */
function parseArgs(args, valued, booleans) {
  const out = { rest: [] };
  for (let i = 0; i < args.length; i++) {
    const a = args[i];
    if (valued.includes(a)) {
      if (i + 1 >= args.length) throw new Error(`${a} needs a value`);
      out[a.slice(2)] = args[++i];
    } else if (booleans.includes(a)) out[a.slice(2)] = true;
    else if (a.startsWith("--")) throw new Error(`unknown option ${a}`);
    else out.rest.push(a);
  }
  return out;
}

function main() {
  const root =
    process.env.CHANGELOG_ROOT || path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
  const [command, ...args] = process.argv.slice(2);
  let opts;
  try {
    if (command === "check") opts = parseArgs(args, ["--base"], ["--release"]);
    else if (command === "preview") opts = parseArgs(args, [], []);
    else if (command === "release") opts = parseArgs(args, ["--date"], []);
    else throw new Error(command ? `unknown command ${command}` : "no command");
    if (command === "release" ? opts.rest.length !== 1 : opts.rest.length !== 0) {
      throw new Error("wrong arguments");
    }
  } catch (err) {
    process.stderr.write(`changelog: ${err.message}\n${USAGE}`);
    process.exitCode = 2;
    return;
  }

  try {
    if (command === "check") {
      const r = check({ root, base: opts.base, release: opts.release === true });
      if (r.errors.length > 0) {
        for (const e of r.errors) process.stdout.write(`error: ${e}\n`);
        process.exitCode = 1;
        return;
      }
      const n = `${r.entries} ${r.entries === 1 ? "entry" : "entries"}`;
      process.stdout.write(`changelog: ${n} in changes/ check out; ${r.note}\n`);
    } else if (command === "preview") {
      const notes = preview({ root });
      process.stdout.write(notes === "" ? "No entries in changes/ yet.\n" : notes);
    } else {
      const notes = release({ root, version: opts.rest[0], date: opts.date ?? today() });
      process.stderr.write(
        `changelog: wrote ${opts.rest[0]} to CHANGELOG.md and deleted its entries; its notes follow\n`,
      );
      process.stdout.write(notes);
    }
  } catch (err) {
    process.stderr.write(`changelog: ${err.message}\n`);
    process.exitCode = 1;
  }
}

if (process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url)) main();
