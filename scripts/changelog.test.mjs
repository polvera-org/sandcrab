// node --test scripts/changelog.test.mjs
// The changelog from per-PR entries (changelog.mjs, #52): parsing an entry, the checks on
// changes/, the rule on CHANGELOG.md edits (against a real git base), preview, release in Keep a
// Changelog form, that releasing the migrated entries (a fixture from before the rename, #23)
// gives back the old [Unreleased] block, and that this repository's own changes/ checks out.
import assert from "node:assert/strict";
import { execFileSync, spawnSync } from "node:child_process";
import {
  cpSync,
  existsSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  readdirSync,
  rmSync,
  symlinkSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import { after, describe, test } from "node:test";
import { fileURLToPath } from "node:url";
import {
  changelogRefusal,
  check,
  parseFragment,
  preview,
  readSections,
  release,
  renderEntry,
} from "./changelog.mjs";

const HERE = path.dirname(fileURLToPath(import.meta.url));
const SCRIPT = path.join(HERE, "changelog.mjs");
const FIXTURE = path.join(HERE, "fixtures", "changelog");
const tmp = mkdtempSync(path.join(tmpdir(), "changelog-"));
after(() => rmSync(tmp, { recursive: true, force: true }));

const README = `# Changelog entries

## Sections

- \`Release\`: archives.
- \`crabagent\`: the agent.
- \`Fixed\`: fixes.
`;
const HEADER = "# Changelog\n\nAll notable changes. Keep a Changelog.\n\n";
const HISTORY = `${HEADER}## [0.3.0] - 2026-12-07\n\n### crabagent\n- Old entry.\n`;

let n = 0;
/** A folder with changes/README.md, CHANGELOG.md and the given entries. */
function repo(entries = {}, { changelog = HISTORY, readme = README } = {}) {
  const root = path.join(tmp, `r${++n}`);
  mkdirSync(path.join(root, "changes"), { recursive: true });
  writeFileSync(path.join(root, "changes", "README.md"), readme);
  writeFileSync(path.join(root, "CHANGELOG.md"), changelog);
  for (const [name, text] of Object.entries(entries)) {
    writeFileSync(path.join(root, "changes", name), text);
  }
  return root;
}

const entry = (section, body, issues) =>
  `---\nsection: ${section}\n${issues ? `issues: ${issues}\n` : ""}---\n${body}\n`;

const git = (root, ...args) =>
  execFileSync("git", args, { cwd: root, encoding: "utf8", stdio: ["ignore", "pipe", "pipe"] });

/** `repo(...)` as a git repository with one commit on `base`, then on branch `work`. */
function gitRepo(entries, opts) {
  const root = repo(entries, opts);
  git(root, "init", "-q", "-b", "base");
  git(root, "config", "user.email", "t@example.invalid");
  git(root, "config", "user.name", "t");
  git(root, "config", "commit.gpgsign", "false");
  git(root, "add", "-A");
  git(root, "commit", "-qm", "base");
  git(root, "switch", "-qc", "work");
  return root;
}

describe("parseFragment", () => {
  const sections = ["Release", "crabagent", "Rootfs (libkrun, Firecracker)"];

  test("section, issues and the text", () => {
    const text =
      "---\nsection: crabagent   # a heading\nissues: [24, #17]\n---\n\n**Bold.** Text\nmore.\n\n";
    assert.deepEqual(parseFragment(text, sections), {
      entry: { section: "crabagent", issues: [24, 17], body: "**Bold.** Text\nmore." },
      errors: [],
    });
  });

  test("a section name with spaces and parentheses", () => {
    const { entry: e } = parseFragment(entry("Rootfs (libkrun, Firecracker)", "Text."), sections);
    assert.equal(e.section, "Rootfs (libkrun, Firecracker)");
  });

  test("issues may be left out, or empty; CRLF reads as LF", () => {
    assert.deepEqual(parseFragment("---\r\nsection: Release\r\n---\r\nText.\r\n", sections).entry, {
      section: "Release",
      issues: [],
      body: "Text.",
    });
    assert.deepEqual(parseFragment(entry("Release", "Text.", "[]"), sections).entry.issues, []);
  });

  const refused = [
    ["no front matter", "Text.\n", /starts with a `---` front matter/],
    ["front matter never closed", "---\nsection: Release\nText.\n", /front matter never ends/],
    ["no section", "---\nissues: [1]\n---\nText.\n", /no `section`/],
    ["a section not in the list", entry("Agents", "Text."), /section "Agents" is not one of/],
    ["a section in the wrong case", entry("Crabagent", "Text."), /section "Crabagent" is not/],
    ["an unknown key", "---\nsection: Release\ntitle: x\n---\nText.\n", /unknown key `title`/],
    ["a key twice", "---\nsection: Release\nsection: Release\n---\nText.\n", /`section` twice/],
    ["a line that is no key", "---\nsection: Release\njust words\n---\nText.\n", /not `key: value`/],
    ["issues not a list", entry("Release", "Text.", "24"), /issues.*\[24\]/],
    ["an issue that is no number", entry("Release", "Text.", "[2a]"), /issues.*\[24\]/],
    ["an issue twice", entry("Release", "Text.", "[4, 4]"), /#4 twice/],
    ["an empty text", entry("Release", ""), /no text/],
    ["a blank line in the text", entry("Release", "One.\n\nTwo."), /one paragraph/],
    ["a leading list marker", entry("Release", "- Text."), /without the leading/],
    ["a leading heading", entry("Release", "### Release"), /without the leading/],
    [
      "a text line over 118 characters",
      entry("Release", `Short.\n${"x".repeat(119)}`),
      /text line 2 is 119 characters \(at most 118\)/,
    ],
    ["the issue in the text too", entry("Release", "Text (#24).", "[24]"), /\(#24\) is in the text/],
    [
      "the issue in the middle of a list in the text",
      entry("Release", "Text (#1, #24, #3).", "[24]"),
      /\(#24\) is in the text/,
    ],
  ];
  for (const [what, text, why] of refused) {
    test(`refused: ${what}`, () => {
      const { entry: e, errors } = parseFragment(text, sections);
      assert.equal(e, null);
      assert.ok(
        errors.some((x) => why.test(x)),
        `${JSON.stringify(errors)} has no ${why}`,
      );
    });
  }

  test("a text line of exactly 118 characters passes", () => {
    const { errors } = parseFragment(entry("Release", "x".repeat(118)), sections);
    assert.deepEqual(errors, []);
  });

  test("an issue number that only begins another in the text is no repeat", () => {
    for (const body of ["Text (#24).", "Text (#20, #1).", "Text (#1, #24)."]) {
      const { entry: e, errors } = parseFragment(entry("Release", body, "[2]"), sections);
      assert.deepEqual(errors, [], body);
      assert.deepEqual(e.issues, [2]);
    }
  });
});

describe("renderEntry", () => {
  test("a bullet, the rest indented by two", () => {
    assert.equal(renderEntry({ body: "One\ntwo.", issues: [] }), "- One\n  two.");
  });

  test("issues go before the final full stop, joined", () => {
    assert.equal(renderEntry({ body: "Text.", issues: [15, 17] }), "- Text (#15, #17).");
    assert.equal(renderEntry({ body: "Text", issues: [5] }), "- Text (#5)");
  });

  test("a last line the issues push over 120 columns wraps at a space", () => {
    const words = "word ".repeat(23).trim(); // 114 characters
    const out = renderEntry({ body: `${words}.`, issues: [52] });
    for (const line of out.split("\n")) assert.ok(line.length <= 120, line);
    assert.equal(out, `- ${words}\n  (#52).`);
  });
});

describe("readSections", () => {
  test("the backticked names under ## Sections, in order", () => {
    assert.deepEqual(readSections(README), ["Release", "crabagent", "Fixed"]);
  });

  test("this repository's list holds every section CHANGELOG.md's last releases use", () => {
    const real = readSections(readFileSync(path.join(HERE, "..", "changes", "README.md"), "utf8"));
    // `crabagent` became `sandcrab-agent (formerly crabagent)` with the rename (#23), then
    // `crab (formerly sandcrab-agent)` with the rename to `crab` (#140).
    const agent = "crab (formerly sandcrab-agent)";
    for (const s of ["Release", agent, "Rootfs (libkrun, Firecracker)", "Benchmarks"]) {
      assert.ok(real.includes(s), s);
    }
  });

  test("no list: an error", () => {
    assert.throws(() => readSections("# Changelog entries\n"), /no sections/);
  });
});

describe("check: the entries", () => {
  test("good entries pass; README.md is not an entry", () => {
    const root = repo({ "52-a.md": entry("crabagent", "Text.", "[52]") });
    const r = check({ root, base: null });
    assert.deepEqual(r.errors, []);
    assert.equal(r.entries, 1);
  });

  test("a bad entry fails, named by its file", () => {
    const root = repo({ "52-a.md": entry("Agents", "Text.") });
    const r = check({ root, base: null });
    assert.match(r.errors.join("\n"), /changes\/52-a\.md: section "Agents"/);
  });

  test("an entry with no text fails", () => {
    const root = repo({ "52-a.md": "---\nsection: Release\n---\n\n" });
    assert.match(check({ root, base: null }).errors.join("\n"), /changes\/52-a\.md: no text/);
  });

  test("file names: <number>-<slug>.md, nothing else in changes/", () => {
    const root = repo({
      "notes.md": entry("Release", "Text."),
      "52-Big_Name.md": entry("Release", "Text."),
      "52-ok.txt": "x",
    });
    mkdirSync(path.join(root, "changes", "sub"));
    const errors = check({ root, base: null }).errors.join("\n");
    assert.match(errors, /changes\/notes\.md: name it <issue>-<short-slug>\.md/);
    assert.match(errors, /changes\/52-Big_Name\.md: name it/);
    assert.match(errors, /changes\/52-ok\.txt: name it/);
    assert.match(errors, /changes\/sub: name it/);
  });

  test("no changes/README.md: an error, not a crash", () => {
    const root = repo();
    rmSync(path.join(root, "changes", "README.md"));
    assert.match(check({ root, base: null }).errors.join("\n"), /changes\/README\.md/);
  });

  test("CHANGELOG.md with an [Unreleased] block: refused (entries go in changes/)", () => {
    for (const heading of ["## [Unreleased]", "## Unreleased"]) {
      const changelog = HISTORY.replace("## [0.3.0]", `${heading}\n\n- x\n\n## [0.3.0]`);
      const root = repo({}, { changelog });
      assert.match(check({ root, base: null }).errors.join("\n"), /\[Unreleased\]/, heading);
    }
  });
});

describe("check: CHANGELOG.md edits against the base", () => {
  test("no base (no git): the entries only, and it says so", () => {
    const root = repo({ "52-a.md": entry("Release", "Text.") });
    const r = check({ root });
    assert.deepEqual(r.errors, []);
    assert.match(r.note, /CHANGELOG\.md not compared: not a git checkout/);
  });

  test("a shallow clone: the entries only, even with a sneaked-in line, and it says so", () => {
    const source = gitRepo();
    writeFileSync(path.join(source, "CHANGELOG.md"), HISTORY + "- Sneaked in.\n");
    git(source, "commit", "-qam", "edit");
    const root = path.join(tmp, `shallow${++n}`);
    git(tmp, "-c", "protocol.file.allow=always", "clone", "-q", "--depth", "1", "--branch", "work", `file://${source}`, root);
    const r = check({ root });
    assert.deepEqual(r.errors, []);
    assert.match(r.note, /CHANGELOG\.md not compared: a shallow clone has no base/);
  });

  test("a shallow clone with an explicit --base: an error, not a silent pass", () => {
    const source = gitRepo();
    writeFileSync(path.join(source, "CHANGELOG.md"), HISTORY + "- Sneaked in.\n");
    git(source, "commit", "-qam", "edit");
    const root = path.join(tmp, `shallow${++n}`);
    git(tmp, "-c", "protocol.file.allow=always", "clone", "-q", "--depth", "1", "--branch", "work", `file://${source}`, root);
    const r = check({ root, base: "base" });
    assert.equal(r.errors.length, 1, JSON.stringify(r.errors));
    assert.match(r.errors[0], /--base base: a shallow clone has no history to compare with/);
  });

  test("a line added to CHANGELOG.md outside a release: refused", () => {
    const root = gitRepo();
    writeFileSync(
      path.join(root, "CHANGELOG.md"),
      HISTORY.replace("## [0.3.0]", "## [Unreleased]\n\n### crabagent\n- Sneaked in.\n\n## [0.3.0]"),
    );
    const r = check({ root, base: "base" });
    const errors = r.errors.join("\n");
    assert.match(errors, /CHANGELOG\.md gains lines outside a release[\s\S]*Sneaked in/);
    assert.match(errors, /changes\//);
  });

  test("a line added under an old release: refused", () => {
    const root = gitRepo();
    writeFileSync(path.join(root, "CHANGELOG.md"), HISTORY + "- Sneaked in.\n");
    assert.match(
      check({ root, base: "base" }).errors.join("\n"),
      /gains lines outside a release[\s\S]*\+ - Sneaked in\./,
    );
  });

  test("a root reached through a symlink (macOS's tmpdir) is still compared", () => {
    const real = gitRepo();
    const root = path.join(tmp, `link${++n}`);
    symlinkSync(real, root, "dir");
    writeFileSync(path.join(root, "CHANGELOG.md"), HISTORY + "- Sneaked in.\n");
    const r = check({ root, base: "base" });
    assert.match(r.errors.join("\n"), /CHANGELOG\.md gains lines outside a release/);
    assert.match(r.note, /compared with base/);
  });

  test("uncommitted and committed edits both count", () => {
    const root = gitRepo();
    writeFileSync(path.join(root, "CHANGELOG.md"), HISTORY + "- Sneaked in.\n");
    assert.equal(check({ root, base: "base" }).errors.length, 1);
    git(root, "commit", "-qam", "edit");
    assert.equal(check({ root, base: "base" }).errors.length, 1);
  });

  test("lines only removed (this migration: [Unreleased] moved to changes/): allowed", () => {
    const old = HISTORY.replace("## [0.3.0]", "## [Unreleased]\n\n### crabagent\n- x (#1).\n\n## [0.3.0]");
    const root = gitRepo({}, { changelog: old });
    writeFileSync(path.join(root, "CHANGELOG.md"), HISTORY);
    writeFileSync(path.join(root, "changes", "1-x.md"), entry("crabagent", "x.", "[1]"));
    git(root, "add", "-A");
    git(root, "commit", "-qm", "migrate");
    const r = check({ root, base: "base" });
    assert.deepEqual(r.errors, []);
    assert.match(r.note, /compared with base/);
  });

  test("a release (a new `## [<version>] - <date>` heading) may add lines anywhere", () => {
    const root = gitRepo({ "52-a.md": entry("crabagent", "New.", "[52]") });
    release({ root, version: "0.4.0", date: "2026-12-31" });
    const text = readFileSync(path.join(root, "CHANGELOG.md"), "utf8");
    writeFileSync(path.join(root, "CHANGELOG.md"), text.replace("- Old entry.", "- Old entry, fixed."));
    const r = check({ root, base: "base" });
    assert.deepEqual(r.errors, []);
    assert.match(r.note, /compared with base/);
  });

  test("a version heading the base already has is no release", () => {
    const root = gitRepo();
    writeFileSync(
      path.join(root, "CHANGELOG.md"),
      HISTORY.replace("- Old entry.", "## [0.3.0] - 2026-12-07\n- x"),
    );
    assert.equal(check({ root, base: "base" }).errors.length, 1);
  });

  test("a heading not in Keep a Changelog form is no release", () => {
    const root = gitRepo();
    writeFileSync(
      path.join(root, "CHANGELOG.md"),
      HISTORY.replace("## [0.3.0]", "## 0.4.0 (2026-12-31)\n- x\n\n## [0.3.0]"),
    );
    assert.equal(check({ root, base: "base" }).errors.length, 1);
  });

  test("--release allows the edit", () => {
    const root = gitRepo();
    writeFileSync(path.join(root, "CHANGELOG.md"), HISTORY + "- Fixed typo.\n");
    assert.deepEqual(check({ root, base: "base", release: true }).errors, []);
  });

  test("a base that does not resolve: an error, not a silent pass", () => {
    const root = gitRepo();
    assert.match(check({ root, base: "nope" }).errors.join("\n"), /nope/);
  });

  test("no --base and no origin: says so, checks the entries", () => {
    const root = gitRepo();
    const r = check({ root });
    assert.deepEqual(r.errors, []);
    assert.match(r.note, /origin\/main is not fetched/);
  });
});

describe("changelogRefusal", () => {
  test("added lines only matter; a release heading new to the base allows them", () => {
    const diff =
      "--- a/CHANGELOG.md\n+++ b/CHANGELOG.md\n@@ -1 +1,2 @@\n-gone\n+## [1.0.0] - 2026-01-01\n";
    assert.equal(changelogRefusal({ diff, baseText: "" }), null);
    assert.notEqual(changelogRefusal({ diff, baseText: "## [1.0.0] - 2026-01-01\n" }), null);
    assert.equal(changelogRefusal({ diff: "-gone\n", baseText: "" }), null);
    assert.notEqual(changelogRefusal({ diff: "+## [Unreleased]\n", baseText: "" }), null);
  });
});

describe("preview", () => {
  test("the notes the next release would write, sections in the README's order", () => {
    const root = repo({
      "9-fix.md": entry("Fixed", "Fixed.", "[9]"),
      "20-b.md": entry("crabagent", "Second."),
      "3-a.md": entry("crabagent", "First."),
    });
    assert.equal(preview({ root }), "### crabagent\n- First.\n- Second.\n\n### Fixed\n- Fixed (#9).\n");
    assert.equal(readdirSync(path.join(root, "changes")).length, 4, "preview deletes nothing");
  });

  test("no entries: empty", () => {
    assert.equal(preview({ root: repo() }), "");
  });
});

describe("release", () => {
  test("writes [version] - date above the newest release, deletes the entries, returns the notes", () => {
    const root = repo({ "1-a.md": entry("crabagent", "A."), "2-b.md": entry("Release", "B.") });
    const notes = release({ root, version: "0.4.0", date: "2026-12-31" });
    assert.equal(notes, "### Release\n- B.\n\n### crabagent\n- A.\n");
    assert.equal(
      readFileSync(path.join(root, "CHANGELOG.md"), "utf8"),
      `${HEADER}## [0.4.0] - 2026-12-31\n\n${notes}\n## [0.3.0] - 2026-12-07\n\n### crabagent\n- Old entry.\n`,
    );
    assert.deepEqual(readdirSync(path.join(root, "changes")), ["README.md"]);
  });

  test("refuses, changing nothing: no entries, a bad entry, a version already there, a bad version or date", () => {
    const cases = [
      [repo(), "0.4.0", "2026-12-31", /no entries/],
      [repo({ "1-a.md": entry("Agents", "A.") }), "0.4.0", "2026-12-31", /section "Agents"/],
      [repo({ "1-a.md": entry("Release", "A.") }), "0.3.0", "2026-12-31", /0\.3\.0 is already/],
      [repo({ "1-a.md": entry("Release", "A.") }), "v0.4.0", "2026-12-31", /version/],
      [repo({ "1-a.md": entry("Release", "A.") }), "0.4.0", "2026-02-30", /date/],
    ];
    for (const [root, version, date, why] of cases) {
      const before = readdirSync(path.join(root, "changes"));
      assert.throws(() => release({ root, version, date }), why);
      assert.equal(readFileSync(path.join(root, "CHANGELOG.md"), "utf8"), HISTORY);
      assert.deepEqual(readdirSync(path.join(root, "changes")), before);
    }
  });

  test("refuses while CHANGELOG.md still has an [Unreleased] block", () => {
    const changelog = HISTORY.replace("## [0.3.0]", "## [Unreleased]\n\n## [0.3.0]");
    const root = repo({ "1-a.md": entry("Release", "A.") }, { changelog });
    assert.throws(() => release({ root, version: "0.4.0", date: "2026-12-31" }), /\[Unreleased\]/);
  });

  test("a pre-release version is a version", () => {
    const root = repo({ "1-a.md": entry("Release", "A.") });
    release({ root, version: "0.4.0-rc.1", date: "2026-12-31" });
    assert.match(readFileSync(path.join(root, "CHANGELOG.md"), "utf8"), /^## \[0\.4\.0-rc\.1\] - 2026-12-31$/m);
  });

  test("a CHANGELOG.md with no release yet gets the first one at the end", () => {
    const root = repo({ "1-a.md": entry("Release", "A.") }, { changelog: HEADER });
    release({ root, version: "0.1.0", date: "2026-12-31" });
    assert.equal(
      readFileSync(path.join(root, "CHANGELOG.md"), "utf8"),
      `${HEADER}## [0.1.0] - 2026-12-31\n\n### Release\n- A.\n`,
    );
  });
});

describe("the command", () => {
  const run = (root, ...args) =>
    spawnSync(process.execPath, [SCRIPT, ...args], {
      encoding: "utf8",
      env: { ...process.env, CHANGELOG_ROOT: root },
    });

  test("release prints the notes on stdout; the date defaults to today", () => {
    const root = repo({ "1-a.md": entry("Release", "A.") });
    const r = run(root, "release", "0.4.0");
    assert.equal(r.status, 0, r.stderr);
    assert.equal(r.stdout, "### Release\n- A.\n");
    const today = new Date().toLocaleDateString("sv-SE"); // YYYY-MM-DD, local
    assert.match(
      readFileSync(path.join(root, "CHANGELOG.md"), "utf8"),
      new RegExp(`## \\[0\\.4\\.0\\] - ${today}`),
    );
  });

  test("release --date sets the day", () => {
    const root = repo({ "1-a.md": entry("Release", "A.") });
    assert.equal(run(root, "release", "0.4.0", "--date", "2026-12-31").status, 0);
    assert.match(readFileSync(path.join(root, "CHANGELOG.md"), "utf8"), /## \[0\.4\.0\] - 2026-12-31/);
  });

  test("check exits 1 on a bad entry or a refused edit, 0 on good ones; a bad command exits 2", () => {
    assert.equal(run(repo({ "1-a.md": entry("Agents", "A.") }), "check").status, 1);
    const ok = run(repo({ "1-a.md": entry("Release", "A.") }), "check");
    assert.equal(ok.status, 0, ok.stdout + ok.stderr);
    assert.match(ok.stdout, /1 entry in changes\//);
    const edited = gitRepo();
    writeFileSync(path.join(edited, "CHANGELOG.md"), HISTORY + "- Sneaked in.\n");
    const refused = run(edited, "check", "--base", "base");
    assert.equal(refused.status, 1);
    assert.match(refused.stdout, /^error: CHANGELOG\.md gains lines outside a release/m);
    assert.equal(run(repo(), "frobnicate").status, 2);
    assert.equal(run(repo(), "release").status, 2);
    assert.equal(run(repo(), "check", "extra").status, 2);
    assert.equal(run(repo(), "check", "--base").status, 2);
  });

  test("preview with no entries says so", () => {
    const r = run(repo(), "preview");
    assert.equal(r.status, 0);
    assert.equal(r.stdout, "No entries in changes/ yet.\n");
  });
});

describe("fixture: releasing the entries migrated from 0.4.0's [Unreleased] block", () => {
  test("release 0.4.0 writes Keep a Changelog output grouped by section, the old block word for word", () => {
    const root = path.join(tmp, "fixture");
    cpSync(path.join(FIXTURE, "changes"), path.join(root, "changes"), { recursive: true });
    cpSync(path.join(FIXTURE, "CHANGELOG.md"), path.join(root, "CHANGELOG.md"));
    const notes = release({ root, version: "0.4.0", date: "2026-12-31" });

    // expected-0.4.0.md is CHANGELOG.md as it was before the migration (header, [Unreleased] and
    // 0.3.0) with `## [Unreleased]` renamed `## [0.4.0] - 2026-12-31`.
    const expected = readFileSync(path.join(FIXTURE, "expected-0.4.0.md"), "utf8");
    assert.equal(readFileSync(path.join(root, "CHANGELOG.md"), "utf8"), expected);
    assert.deepEqual(
      notes.split("\n").filter((l) => l.startsWith("### ")),
      ["### crabagent", "### Rootfs (libkrun, Firecracker)", "### Benchmarks"],
    );
    assert.deepEqual(readdirSync(path.join(root, "changes")), ["README.md"]);
  });

});

describe("this repository's changes/", () => {
  // The fixture above is the migration as it was before the rename (#23); this checks the real
  // entries, whatever they are now.
  const root = path.join(HERE, "..");

  test("every entry checks out", () => {
    const r = check({ root, base: null });
    assert.deepEqual(r.errors, []);
  });

  test("preview renders them, every line within 120 columns", () => {
    const notes = preview({ root });
    for (const line of notes.split("\n")) assert.ok(line.length <= 120, line);
  });
});
