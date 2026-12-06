#!/usr/bin/env bash
# Stage docs/site for GitHub Pages into $1 (default _site).
# - The crabagent-built landing page becomes the site root; the docs hub moves to docs.html.
# - Links that point into the repo (../X.md, ../../crates/...) become GitHub blob URLs,
#   since Pages serves only docs/site.
# - landing-src (Vite sources) and dev-only files are left out.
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

# Top-level pages: ../../X → repo root, ../X → docs/X.
for f in "$out"/*.html; do
  sed -i.bak -E \
    -e "s#\"\.\./\.\./([^\"]*)\"#\"$repo/\1\"#g" \
    -e "s#\"\.\./([^\"]*)\"#\"$repo/docs/\1\"#g" "$f"
done
rm -f "$out"/*.bak

# Hub → docs.html; landing → root (its one ../ link is to benchmarks.html).
mv "$out/index.html" "$out/docs.html"
sed -e 's#"\.\./benchmarks\.html"#"benchmarks.html"#g' "$out/landing/index.html" > "$out/index.html"
for f in "$out"/landing/*; do
  [ -f "$f" ] && [ "$(basename "$f")" != index.html ] && cp "$f" "$out/"
done
mkdir -p "$out/assets"
cp -R "$out"/landing/assets/. "$out/assets/"
touch "$out/.nojekyll"
echo "staged $(find "$out" -type f | wc -l | tr -d ' ') files in $out"
