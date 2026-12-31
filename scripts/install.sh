#!/bin/sh
# Install a Sandcrab release: download the archive for this host, verify its SHA-256 against
# the release's SHA256SUMS, unpack it under the Sandcrab state dir and link the binaries.
#
#   curl -fsSL https://raw.githubusercontent.com/polvera-org/sandcrab/main/scripts/install.sh | sh
#
# Environment:
#   SANDCRAB_VERSION       release to install, e.g. 0.2.0 (default: the latest published release)
#                          (0.5.7 is the first that finds its own crabd; before it, also set
#                          SANDCRAB_CRABD to $SANDCRAB_HOME/dist/current/crabd in your shell profile)
#   SANDCRAB_HOME          state dir (default: ~/.sandcrab); the release lands in $SANDCRAB_HOME/dist
#   SANDCRAB_BIN_DIR       where to link sandcrab, crab, sandcrab-agent and sandcrab-krun
#                          (default: ~/.local/bin)
#   SANDCRAB_INSTALL_FROM  a local directory holding the archive and SHA256SUMS, instead of
#                          downloading (offline hosts, testing a draft release)
#
# Nothing here needs root. Supported: Linux x86_64 / arm64 (glibc 2.39+), macOS arm64 (ad-hoc
# signed, not notarized: fine for this script, blocked by Gatekeeper after a browser download).
set -eu

repo="polvera-org/sandcrab"
home="${SANDCRAB_HOME:-$HOME/.sandcrab}"
bin_dir="${SANDCRAB_BIN_DIR:-$HOME/.local/bin}"

say() { printf '%s\n' "$*"; }
die() { printf 'install: %s\n' "$*" >&2; exit 1; }
need() { command -v "$1" >/dev/null 2>&1 || die "missing required command: $1"; }

need uname; need tar; need mktemp

case "$(uname -s)" in
  Linux) os=linux ;;
  Darwin) os=macos ;;
  *) die "unsupported OS: $(uname -s) (Linux and macOS only; on Windows use WSL2)" ;;
esac
case "$(uname -m)" in
  x86_64 | amd64) arch=x86_64 ;;
  aarch64 | arm64) arch=aarch64 ;;
  *) die "unsupported architecture: $(uname -m)" ;;
esac
case "$os-$arch" in
  linux-x86_64) target=x86_64-unknown-linux-gnu ;;
  linux-aarch64) target=aarch64-unknown-linux-gnu ;;
  macos-aarch64) target=aarch64-apple-darwin ;;
  *) die "no release for $os on $arch" ;;
esac

if [ "$os" = linux ]; then
  # Binaries are built on Ubuntu 24.04. Refuse early rather than fail at first run.
  glibc="$(getconf GNU_LIBC_VERSION 2>/dev/null | awk '{print $2}')" || glibc=""
  [ -n "$glibc" ] || die "this host does not use glibc (musl?); build from source instead"
  major="${glibc%%.*}"; minor="${glibc#*.}"; minor="${minor%%.*}"
  if [ "$major" -lt 2 ] || { [ "$major" -eq 2 ] && [ "$minor" -lt 39 ]; }; then
    die "glibc $glibc is too old: the release needs 2.39 or newer (Ubuntu 24.04+, Debian 13+)"
  fi
fi

if command -v sha256sum >/dev/null 2>&1; then
  sha256() { sha256sum "$1" | awk '{print $1}'; }
elif command -v shasum >/dev/null 2>&1; then
  sha256() { shasum -a 256 "$1" | awk '{print $1}'; }
else
  die "missing required command: sha256sum or shasum"
fi

tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT INT TERM

from="${SANDCRAB_INSTALL_FROM:-}"
version="${SANDCRAB_VERSION:-}"
version="${version#v}"

if [ -z "$from" ]; then
  need curl
  if [ -z "$version" ]; then
    # The "latest" page redirects to .../releases/tag/v<version>; no API token or JSON parser needed.
    url="$(curl -fsSL -o /dev/null -w '%{url_effective}' "https://github.com/$repo/releases/latest")" ||
      die "cannot find the latest release (network?)"
    case "$url" in
      */releases/tag/v*) version="${url##*/v}" ;;
      *)
        # "latest" skips pre-releases. Fall back to the newest published release of any kind.
        version="$(curl -fsSL "https://api.github.com/repos/$repo/releases?per_page=1" 2>/dev/null |
          sed -n 's/.*"tag_name": *"v\([^"]*\)".*/\1/p' | head -n 1)" || version=""
        [ -n "$version" ] || die "no published release found; set SANDCRAB_VERSION"
        ;;
    esac
  fi
elif [ -z "$version" ]; then
  # shellcheck disable=SC2012 # one known file name pattern
  found="$(ls "$from"/sandcrab-*-"$target".tar.gz 2>/dev/null | head -n 1)"
  [ -n "$found" ] || die "no sandcrab-*-$target.tar.gz in $from"
  version="${found##*/sandcrab-}"; version="${version%-"$target".tar.gz}"
fi

case "$version" in
  *[!0-9A-Za-z.+-]* | "") die "bad version: '$version'" ;;
esac
name="sandcrab-$version-$target"
archive="$name.tar.gz"

if [ -n "$from" ]; then
  [ -f "$from/$archive" ] || die "missing $from/$archive"
  [ -f "$from/SHA256SUMS" ] || die "missing $from/SHA256SUMS"
  cp "$from/$archive" "$from/SHA256SUMS" "$tmp/"
else
  base="https://github.com/$repo/releases/download/v$version"
  say "Downloading $archive"
  curl -fsSL --proto '=https' --tlsv1.2 -o "$tmp/$archive" "$base/$archive" ||
    die "download failed: $base/$archive"
  curl -fsSL --proto '=https' --tlsv1.2 -o "$tmp/SHA256SUMS" "$base/SHA256SUMS" ||
    die "download failed: $base/SHA256SUMS"
fi

want="$(awk -v f="$archive" '$2 == f {print $1}' "$tmp/SHA256SUMS")"
[ -n "$want" ] || die "$archive is not listed in SHA256SUMS"
got="$(sha256 "$tmp/$archive")"
[ "$want" = "$got" ] || die "checksum mismatch for $archive (expected $want, got $got)"
say "Checksum OK"

# The archive has exactly one top-level directory; anything else is not ours.
if tar -tzf "$tmp/$archive" | grep -v "^$name/" | grep -q .; then
  die "unexpected paths in $archive"
fi
mkdir -p "$tmp/x"
tar -xzf "$tmp/$archive" -C "$tmp/x"
for f in sandcrab crabd crabd.sha256; do
  [ -f "$tmp/x/$name/$f" ] || die "archive is missing $f"
done
[ "$(awk '{print $1}' "$tmp/x/$name/crabd.sha256")" = "$(sha256 "$tmp/x/$name/crabd")" ] ||
  die "crabd does not match crabd.sha256"

dist="$home/dist"
mkdir -p "$dist" "$bin_dir"
chmod 700 "$home" 2>/dev/null || true
# Replace only this exact release directory.
rm -rf "${dist:?}/$name"
mv "$tmp/x/$name" "$dist/$name"
ln -sfn "$name" "$dist/current"

for b in sandcrab crab sandcrab-agent sandcrab-krun; do
  [ -f "$dist/$name/$b" ] && ln -sf "$dist/current/$b" "$bin_dir/$b"
done
# `crabagent` (the agent's name before 0.4.0) is no longer shipped: drop the link an older
# install made, and only that one (it now points at nothing).
old_link="$bin_dir/crabagent"
if [ -L "$old_link" ] && [ ! -e "$old_link" ] && [ "$(readlink "$old_link")" = "$dist/current/crabagent" ]; then
  rm -f "$old_link"
fi
# `sandcrab` looks for templates in ./templates, then $SANDCRAB_HOME/templates. Keep an existing one.
if [ ! -e "$home/templates" ]; then
  ln -s "dist/current/templates" "$home/templates"
  templates_note=""
else
  templates_note="
Note: $home/templates already exists and was left alone. The release's templates are in
$dist/current/templates (use --templates-dir, or replace yours)."
fi

say "
Sandcrab $version installed.
  release:   $dist/$name
  binaries:  $bin_dir/sandcrab (and crab, sandcrab-agent, sandcrab-krun)
$templates_note
Add to your shell profile:

  export PATH=\"$bin_dir:\$PATH\"

Then:

  sandcrab doctor --backend docker
  $dist/current/templates/build.sh        # build and pin the template images
  sandcrab --backend docker run -t base -- 'uname -a'

Other backends and host setup: $dist/current/INSTALL.md"
if [ "$os" = macos ]; then
  say "
The macOS binaries are ad-hoc signed and not notarized. They run as installed here; an
archive downloaded with a browser needs: xattr -dr com.apple.quarantine <dir>"
fi
