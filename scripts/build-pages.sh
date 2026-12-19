#!/usr/bin/env bash
# Stage docs/site for GitHub Pages into $1 (default _site).
# - Only tracked files ship: `git ls-files docs/site` decides the input set, and the output
#   directory is deleted first, so untracked, ignored or stale files never reach Pages.
# - The landing page becomes the site root; the docs hub moves to docs.html and the landing
#   stays usable at landing/.
# - Links that point into the repo (../X.md, ../../crates/...) become GitHub blob URLs under
#   main, since Pages serves only docs/site. They resolve once the target is merged to main.
# - landing-src (Vite sources), generator input and READMEs are left out.
# The route table is docs/design/site-labels-and-routes.md (B05); scripts/check-pages.py
# checks the staged result.
set -euo pipefail
out=${1:-_site}
repo=https://github.com/polvera-org/sandcrab/blob/main
cd "$(dirname "$0")/.."
rm -rf "$out"
mkdir -p "$out"
git ls-files -z docs/site \
  | grep -zvE '^docs/site/(landing-src/|presentation/extract-data\.py$|.*README\.md$)' \
  | while IFS= read -r -d '' f; do
      dst="$out/${f#docs/site/}"
      mkdir -p "$(dirname "$dst")"
      cp "$f" "$dst"
    done

# Top-level pages (R2): ../../X → repo root, ../X → docs/X. X keeps its query and fragment.
for f in "$out"/*.html; do
  sed -i.bak -E \
    -e "s#\"\.\./\.\./([^\"]*)\"#\"$repo/\1\"#g" \
    -e "s#\"\.\./([^\"]*)\"#\"$repo/docs/\1\"#g" "$f"
done
rm -f "$out"/*.bak

# Hub → docs.html (R3), after R2 so the hub's own ../*.md links are already GitHub URLs.
mv "$out/index.html" "$out/docs.html"

# Landing (R4). Both copies: ../../X → the docs/ tree on GitHub. From the landing's source
# position (docs/site/landing[-src]/) ../../ is docs/, and at /landing/ it escapes the site
# root, so it must never stay local. The nested copy keeps ../<page>.html: at /landing/ those
# resolve inside the staged site.
landing="$out/landing/index.html"
sed -i.bak -E "s#\"\.\./\.\./([^\"]*)\"#\"$repo/docs/\1\"#g" "$landing"
rm -f "$landing.bak"

# Promoted copy: ../<page>.html[?query][#fragment] → <page>.html... only for pages that exist
# at the staged top level (the known local destinations; other ../ targets are left alone).
promoted="$out/index.html"
cp "$landing" "$promoted"
for p in $(cd "$out" && printf '%s\n' *.html); do
  if [ "$p" = index.html ]; then continue; fi
  stem=${p%.html}
  sed -i.bak -E "s#\"\.\./${stem//./\\.}\.html([?#][^\"]*)?\"#\"$p\1\"#g" "$promoted"
done
rm -f "$promoted.bak"

# Landing's other files join the root; its assets win over docs/site/assets on a name clash.
for f in "$out"/landing/*; do
  [ -f "$f" ] && [ "$(basename "$f")" != index.html ] && cp "$f" "$out/"
done
mkdir -p "$out/assets"
cp -R "$out"/landing/assets/. "$out/assets/"
touch "$out/.nojekyll"
echo "staged $(find "$out" -type f | wc -l | tr -d ' ') files in $out"
