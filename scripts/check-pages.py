#!/usr/bin/env python3
"""Check the staged Pages site: routes, local links, fragments, assets and GitHub links.

The site is staged by scripts/build-pages.sh from tracked files only, so this checks exactly
what Pages would publish. Internal references are resolved as URLs under a configurable base
path (default "/", or "/sandcrab/" for the project-Pages subpath), which catches a "../" that
escapes the site root and root-absolute paths that only break under a prefix.

Usage (from the repository root):
    python3 scripts/check-pages.py
    python3 scripts/check-pages.py --base-path /sandcrab/
    python3 scripts/check-pages.py --site "$preview/sandcrab" --base-path /sandcrab/
    python3 scripts/check-pages.py --fixtures

Exit status: 0 when every checked reference resolves, 1 on any problem.
"""

from __future__ import annotations

import argparse
import difflib
import re
import shutil
import subprocess
import sys
import tempfile
from html.parser import HTMLParser
from pathlib import Path, PurePosixPath
from urllib.parse import unquote, urljoin, urlsplit

ROOT = Path(__file__).resolve().parent.parent
BUILD = ROOT / "scripts/build-pages.sh"
FIXTURES = ROOT / "scripts/fixtures/pages"

GITHUB = "https://github.com/polvera-org/sandcrab"

# Every route F01 expects at the origin (or under the repository subpath).
REQUIRED_ROUTES = (
    ".nojekyll",
    "index.html",  # promoted landing, the canonical home
    "landing/index.html",  # nested copy, still usable
    "docs.html",  # the hub
    "walkthrough.html",
    "presentation.html",
    "benchmarks.html",
    "bench-report.html",
    "3d/index.html",
    "3d/render.html",
)
# Sources under docs/site that must never be staged.
EXCLUDED_ROUTES = ("landing-src/", "presentation/extract-data.py")

# Static pages whose brand and Home links must target the canonical root.
STATIC_PAGES = (
    "docs.html",
    "walkthrough.html",
    "benchmarks.html",
    "bench-report.html",
    "presentation.html",
)

CSS_URL = re.compile(r"""url\(\s*(['"]?)([^'")]+)\1\s*\)""")
CSS_IMPORT = re.compile(r"""@import\s+(['"])([^'"]+)\1""")
HTML_ID = re.compile(r"""\b(?:id|name)\s*=\s*["']([^"']+)["']""")
SCHEME = re.compile(r"^[a-zA-Z][a-zA-Z0-9+.-]*:")
HEADING = re.compile(r"^(#{1,6})\s+(.*?)\s*#*\s*$")
LINE_ANCHOR = re.compile(r"L\d+(-L\d+)?")


def css_urls(text: str) -> list[str]:
    return [m.group(2).strip() for m in CSS_URL.finditer(text)] + [
        m.group(2).strip() for m in CSS_IMPORT.finditer(text)
    ]


class RefCollector(HTMLParser):
    """Collect href/src/poster/action, srcset entries and CSS urls with their line numbers."""

    ATTRS = ("href", "src", "poster", "action")

    def __init__(self) -> None:
        super().__init__(convert_charrefs=True)
        self.refs: list[tuple[int, str, str]] = []
        self._style = False

    def handle_starttag(self, tag: str, attrs: list[tuple[str, str | None]]) -> None:
        line = self.getpos()[0]
        if tag == "style":
            self._style = True
        for name, value in attrs:
            if value is None:
                continue
            if name in self.ATTRS:
                self.refs.append((line, name, value))
            elif name == "srcset":
                for entry in value.split(","):
                    bits = entry.strip().split()
                    if bits:
                        self.refs.append((line, "srcset", bits[0]))
            elif name == "style":
                for url in css_urls(value):
                    self.refs.append((line, "style", url))

    def handle_endtag(self, tag: str) -> None:
        if tag == "style":
            self._style = False

    def handle_data(self, data: str) -> None:
        if self._style:
            for url in css_urls(data):
                self.refs.append((self.getpos()[0], "style", url))


class AnchorCollector(HTMLParser):
    """Collect (href, classes, visible text) for every <a> element."""

    def __init__(self) -> None:
        super().__init__(convert_charrefs=True)
        self.anchors: list[tuple[str, set[str], str]] = []
        self._open: tuple[str, set[str], list[str]] | None = None

    def handle_starttag(self, tag: str, attrs: list[tuple[str, str | None]]) -> None:
        if tag != "a":
            return
        attrs_d = dict(attrs)
        self._open = (attrs_d.get("href") or "", set((attrs_d.get("class") or "").split()), [])

    def handle_data(self, data: str) -> None:
        if self._open is not None:
            self._open[2].append(data)

    def handle_endtag(self, tag: str) -> None:
        if tag == "a" and self._open is not None:
            href, classes, text = self._open
            self.anchors.append((href, classes, " ".join("".join(text).split())))
            self._open = None


def exists_exact(root: Path, rel: str) -> bool:
    """True when rel exists below root, matching every path component's case."""
    path = root
    for part in PurePosixPath(rel).parts:
        if part in ("", "."):
            continue
        if part == "..":
            return False
        try:
            names = {entry.name for entry in path.iterdir()}
        except OSError:
            return False
        if part not in names:
            return False
        path = path / part
    return path.exists()


def slugify(heading: str) -> str:
    text = re.sub(r"<[^>]+>", "", heading)
    text = re.sub(r"\[([^\]]*)\]\([^)]*\)", r"\1", text)  # [text](url) -> text
    text = text.replace("`", "")
    text = text.lower()
    text = re.sub(r"[^\w\- ]", "", text)
    return text.replace(" ", "-")


def markdown_anchors(text: str) -> set[str]:
    anchors = set(HTML_ID.findall(text))
    seen: dict[str, int] = {}
    fenced = False
    for line in text.splitlines():
        if line.lstrip().startswith("```") or line.lstrip().startswith("~~~"):
            fenced = not fenced
            continue
        if fenced:
            continue
        match = HEADING.match(line)
        if not match:
            continue
        slug = slugify(match.group(2))
        count = seen.get(slug, 0)
        seen[slug] = count + 1
        anchors.add(slug if count == 0 else f"{slug}-{count}")
    return anchors


class Checker:
    def __init__(self, site: Path, repo: Path, base: str, inventory: bool = True) -> None:
        self.site = site
        self.repo = repo
        self.base = base if base.endswith("/") else base + "/"
        self.inventory = inventory
        self.problems: list[str] = []
        self.warnings: list[str] = []
        self.files = 0
        self.local_refs = 0
        self.github_refs = 0

    def problem(self, staged: str, message: str) -> None:
        self.problems.append(f"{self.source_of(staged)} (staged as {staged}): {message}")

    def warn(self, staged: str, message: str) -> None:
        self.warnings.append(f"{self.source_of(staged)} (staged as {staged}): {message}")

    def source_of(self, staged: str) -> str:
        if staged == "index.html":
            return "docs/site/landing/index.html"
        if staged == "docs.html":
            return "docs/site/index.html"
        if staged.startswith("assets/"):
            rest = staged[len("assets/"):]
            if (self.site / "landing/assets" / rest).exists():
                return f"docs/site/landing/assets/{rest}"
            return f"docs/site/assets/{rest}"
        if "/" not in staged and (self.site / "landing" / staged).exists():
            return f"docs/site/landing/{staged}"
        return f"docs/site/{staged}"

    def run(self) -> list[str]:
        for path in sorted(self.site.rglob("*")):
            if not path.is_file():
                continue
            self.files += 1
            rel = path.relative_to(self.site).as_posix()
            if path.suffix in (".html", ".htm"):
                collector = RefCollector()
                collector.feed(path.read_text(encoding="utf-8", errors="replace"))
                for line, kind, ref in collector.refs:
                    self.check_ref(rel, line, kind, ref)
            elif path.suffix == ".css":
                text = path.read_text(encoding="utf-8", errors="replace")
                for url in css_urls(text):
                    self.check_ref(rel, 0, "css", url)
        if self.inventory:
            self.check_inventory()
        self.check_home_links()
        return self.problems

    def check_ref(self, doc: str, line: int, kind: str, ref: str) -> None:
        ref = ref.strip()
        if not ref:
            return
        where = f" (line {line})" if line else ""
        if ref.startswith("#"):
            self.check_fragment(doc, ref[1:], doc, ref, where)
            return
        if ref.startswith("//") or SCHEME.match(ref):
            if ref.startswith(GITHUB):
                self.check_github(ref, doc, where)
            return
        self.local_refs += 1
        if doc == "index.html" and ref.startswith("../"):
            self.problem(
                doc,
                f'{kind}="{ref}" leaves the promoted landing at the site root{where}',
            )
            return
        target = urljoin(self.base + doc, ref)
        parts = urlsplit(target)
        if not parts.path.startswith(self.base):
            self.problem(
                doc,
                f'{kind}="{ref}" escapes the site prefix {self.base} '
                f"(resolves to {parts.path}){where}",
            )
            return
        rel = unquote(parts.path[len(self.base):])
        if rel == "" or rel.endswith("/"):
            rel += "index.html"
        if not exists_exact(self.site, rel):
            self.problem(doc, f'{kind}="{ref}" -> /{rel} does not exist{where}')
            return
        if parts.fragment:
            self.check_fragment(doc, parts.fragment, rel, ref, where)

    def check_fragment(self, doc: str, fragment: str, target: str, ref: str, where: str) -> None:
        if not fragment:
            return
        fragment = unquote(fragment)
        path = self.site / target
        if path.suffix not in (".html", ".htm"):
            return
        anchors = set(HTML_ID.findall(path.read_text(encoding="utf-8", errors="replace")))
        if fragment not in anchors:
            self.problem(doc, f'{ref}: fragment #{fragment} not found in {target}{where}')

    def check_github(self, url: str, doc: str, where: str) -> None:
        self.github_refs += 1
        parts = urlsplit(url)
        segs = [unquote(s) for s in parts.path.split("/") if s]
        if len(segs) < 4 or segs[:2] != ["povera-org", "sandcrab"]:
            return
        kind, ref = segs[2], segs[3]
        if kind not in ("blob", "tree", "raw") or ref != "main":
            return
        rest = segs[4:]
        if not rest:
            return
        rel = PurePosixPath(*rest).as_posix()
        is_dir = kind == "tree" or parts.path.endswith("/")
        if not exists_exact(self.repo, rel):
            self.problem(doc, f'GitHub link {url}: {rel} does not exist in the local tree{where}')
            return
        if is_dir or not parts.fragment:
            return
        fragment = unquote(parts.fragment)
        if rel.endswith(".md"):
            anchors = markdown_anchors((self.repo / rel).read_text(encoding="utf-8", errors="replace"))
            if fragment not in anchors:
                self.problem(doc, f"GitHub link {url}: fragment #{fragment} not found in {rel}{where}")
        elif not LINE_ANCHOR.fullmatch(fragment):
            self.warn(doc, f"GitHub link {url}: cannot check #{fragment} in {rel}{where}")

    def check_inventory(self) -> None:
        for rel in REQUIRED_ROUTES:
            if not exists_exact(self.site, rel):
                self.problem(rel, "required route is missing")
        for path in sorted(self.site.rglob("*")):
            if not path.is_file():
                continue
            rel = path.relative_to(self.site).as_posix()
            if rel.startswith(EXCLUDED_ROUTES) or rel.endswith("README.md"):
                self.problem(rel, "excluded source was staged")

    def check_home_links(self) -> None:
        for rel in STATIC_PAGES:
            path = self.site / rel
            if not path.exists():
                continue
            collector = AnchorCollector()
            collector.feed(path.read_text(encoding="utf-8", errors="replace"))
            for href, classes, text in collector.anchors:
                is_home = "site-brand" in classes or text == "Home"
                if is_home and not (href == "./" or href.startswith("./#")):
                    self.problem(
                        rel,
                        f'home link "{href}" must target the canonical root "./"',
                    )


def compare_tree(expected: Path, actual: Path) -> list[str]:
    def files(root: Path) -> dict[str, Path]:
        return {p.relative_to(root).as_posix(): p for p in root.rglob("*") if p.is_file()}

    want, got = files(expected), files(actual)
    problems = []
    for rel in sorted(set(want) | set(got)):
        if rel not in got:
            problems.append(f"missing {rel}")
        elif rel not in want:
            problems.append(f"unexpected {rel}")
        elif want[rel].read_bytes() != got[rel].read_bytes():
            problems.append(f"differs {rel}")
            diff = difflib.unified_diff(
                want[rel].read_text(errors="replace").splitlines(),
                got[rel].read_text(errors="replace").splitlines(),
                fromfile=f"expected/{rel}",
                tofile=f"staged/{rel}",
                lineterm="",
            )
            problems.extend("  " + line for line in diff)
    return problems


def stage_fixture(tmp: Path, fixture: Path) -> Path:
    shutil.copytree(fixture / "docs/site", tmp / "docs/site")
    (tmp / "scripts").mkdir()
    shutil.copy2(BUILD, tmp / "scripts/build-pages.sh")
    subprocess.run(["git", "init", "-q", str(tmp)], check=True)
    subprocess.run(["git", "-C", str(tmp), "add", "docs/site"], check=True)
    # Untracked inputs never ship.
    (tmp / "docs/site/untracked.html").write_text("<!doctype html><title>not tracked</title>\n")
    out = tmp / "out"
    subprocess.run(
        [str(tmp / "scripts/build-pages.sh"), str(out)],
        check=True,
        capture_output=True,
        text=True,
    )
    return out


def run_fixtures() -> int:
    failures = 0
    tmp = Path(tempfile.mkdtemp(prefix="pages-fixture-"))
    try:
        fixture = FIXTURES / "valid"
        out = stage_fixture(tmp, fixture)
        for problem in compare_tree(fixture / "expected", out):
            failures += 1
            print(f"FAIL valid: {problem}")
        checker = Checker(out, tmp, "/sandcrab/", inventory=False)
        for problem in checker.run():
            failures += 1
            print(f"FAIL valid: {problem}")
        print(
            f"valid fixture: {checker.files} files, {checker.local_refs} local references, "
            f"{checker.github_refs} GitHub links, {len(checker.problems)} problem(s)"
        )

        landing = tmp / "docs/site/landing/index.html"
        landing.write_text(
            landing.read_text() + '\n<a href="../missing.html">Broken</a>\n', encoding="utf-8"
        )
        out = tmp / "out-broken"
        subprocess.run(
            [str(tmp / "scripts/build-pages.sh"), str(out)],
            check=True,
            capture_output=True,
            text=True,
        )
        checker = Checker(out, tmp, "/sandcrab/", inventory=False)
        problems = checker.run()
        expected_source = "docs/site/landing/index.html"
        if not problems:
            failures += 1
            print("FAIL broken fixture: the broken link was not reported")
        elif not any(expected_source in problem for problem in problems):
            failures += 1
            print(f"FAIL broken fixture: no problem names {expected_source}: {problems}")
        else:
            for problem in problems:
                print(f"broken fixture: {problem}")
            print(f"broken fixture: {len(problems)} problem(s), source path reported")
    finally:
        shutil.rmtree(tmp)
    print("fixtures: pass" if failures == 0 else f"fixtures: {failures} failure(s)")
    return 0 if failures == 0 else 1


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    parser.add_argument("--site", type=Path, help="check an existing staging instead of staging docs/site")
    parser.add_argument(
        "--base-path",
        default="/",
        help='URL prefix the artifact is served under (default "/", project Pages uses "/sandcrab/")',
    )
    parser.add_argument("--fixtures", action="store_true", help="run the staging fixtures only")
    args = parser.parse_args(argv)

    if args.fixtures:
        return run_fixtures()

    if args.site:
        site = args.site
        if not site.is_dir():
            parser.error(f"--site {site} is not a directory")
        cleanup = None
    else:
        cleanup = Path(tempfile.mkdtemp(prefix="pages-check-"))
        site = cleanup / "sandcrab"
        subprocess.run([str(BUILD), str(site)], check=True, cwd=ROOT)

    try:
        checker = Checker(site, ROOT, args.base_path)
        problems = checker.run()
        print(
            f"checked {checker.files} files, {checker.local_refs} local references, "
            f"{checker.github_refs} GitHub links under base {checker.base}"
        )
        for warning in checker.warnings:
            print(f"WARN {warning}")
        for problem in problems:
            print(f"FAIL {problem}")
        if problems:
            print(f"{len(problems)} problem(s)")
            return 1
        print("all routes and references resolve")
        return 0
    finally:
        if cleanup:
            shutil.rmtree(cleanup)


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
