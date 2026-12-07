#!/usr/bin/env bash
# Build and package a standalone static (musl) `crabagent` for a Linux host that already isolates it.
#
# Usage: scripts/package-crabagent-musl.sh [x86_64|aarch64] [--out <dir>] [--expect-version <x.y.z>] [--dry-run]
#
# For containerised hosts that run `crabagent acp --host-sandbox` (Polvo's workspace image is
# debian:bookworm-slim, glibc 2.36; the full Linux release archives need glibc 2.39). Built with
# `--no-default-features --features host-sandbox`: no Docker, Firecracker or libkrun backend, so
# no libkrun dlopen and nothing but the static binary. Native builds only (default: host arch);
# Linux hosts only, with rustup target <arch>-unknown-linux-musl and musl-tools (musl-gcc, which
# `ring`'s C build uses).
#
# Output, in --out (default: <target dir>/dist):
#   crabagent-<version>-<arch>-unknown-linux-musl.tar.gz          one top-level dir of that name,
#                                                                 holding crabagent (0755), LICENSE
#   crabagent-<version>-<arch>-unknown-linux-musl.tar.gz.sha256   "<sha256>  <archive name>"
# It also prints the binary's own SHA-256, for pins that check the extracted file.
#
# --expect-version  fail unless the workspace version equals this (CI passes the tag minus `v`).
# --dry-run         print the plan (version, command, archive layout) without building.
#
# Environment: CARGO_TARGET_DIR honoured (absolute, or relative to the directory you run this from).
set -euo pipefail

usage() {
  sed -n '2,4p' "$0" | sed 's/^# \{0,1\}//' >&2
  exit 2
}

# Resolve relative paths against the caller's cwd (as cargo would) before cd.
abspath() {
  case "$1" in
    /*) printf '%s\n' "$1" ;;
    *) printf '%s/%s\n' "$(pwd)" "$1" ;;
  esac
}

arch=""
out=""
expect_version=""
dry_run=0
while [ "$#" -gt 0 ]; do
  case "$1" in
    --out)
      [ "$#" -ge 2 ] || { echo "--out needs a value" >&2; exit 2; }
      out="$2"; shift ;;
    --out=*) out="${1#--out=}" ;;
    --expect-version)
      [ "$#" -ge 2 ] || { echo "--expect-version needs a value" >&2; exit 2; }
      expect_version="$2"; shift ;;
    --expect-version=*) expect_version="${1#--expect-version=}" ;;
    --dry-run) dry_run=1 ;;
    -h | --help) usage ;;
    -*) echo "unknown option: $1" >&2; usage ;;
    *)
      [ -z "$arch" ] || { echo "unexpected argument: $1" >&2; usage; }
      arch="$1" ;;
  esac
  shift
done

host_arch="$(uname -m)"
[ -n "$arch" ] || arch="$host_arch"
norm_arch() {
  case "$1" in
    x86_64 | amd64) echo x86_64 ;;
    aarch64 | arm64) echo aarch64 ;;
    *) echo "unsupported arch: $1 (x86_64, aarch64)" >&2; exit 2 ;;
  esac
}
arch="$(norm_arch "$arch")"
target="${arch}-unknown-linux-musl"

if [ -n "${CARGO_TARGET_DIR:-}" ]; then
  CARGO_TARGET_DIR="$(abspath "$CARGO_TARGET_DIR")"
  export CARGO_TARGET_DIR
fi
[ -z "$out" ] || out="$(abspath "$out")"

repo="$(cd "$(dirname "$0")/.." && pwd)"
cd "$repo"
target_dir="${CARGO_TARGET_DIR:-$repo/target}"
[ -n "$out" ] || out="$target_dir/dist"

# Native Linux builds only: musl-gcc builds `ring` for the host arch, and the release jobs run
# on a runner of each arch.
host_os="$(uname -s)"
host_arch="$(norm_arch "$host_arch" 2>/dev/null || echo "$host_arch")"
if [ "$host_os" != Linux ] || [ "$host_arch" != "$arch" ]; then
  if [ "$dry_run" = 1 ]; then
    echo "warning: host is $host_os $host_arch, not Linux $arch (a real run refuses this)" >&2
  else
    echo "error: host is $host_os $host_arch; build $target on a Linux $arch host (no cross builds)" >&2
    exit 1
  fi
fi

# Workspace version, as Cargo resolves it (sandcrab-agent inherits version.workspace).
version="$(cargo metadata --no-deps --format-version 1 --offline \
  | tr ',' '\n' | grep -A1 -x '{"name":"sandcrab-agent"' | sed -n 's/^"version":"\(.*\)"$/\1/p' | head -n1)"
if [ -z "$version" ]; then
  # Field order differs (or the package moved): ask cargo for the package id instead.
  version="$(cargo pkgid -p sandcrab-agent | sed 's/.*[#@]//')"
fi
case "$version" in
  [0-9]*.[0-9]*.[0-9]*) ;;
  *) echo "error: could not determine the workspace version (got '$version')" >&2; exit 1 ;;
esac
if [ -n "$expect_version" ] && [ "$expect_version" != "$version" ]; then
  echo "error: workspace version $version != expected $expect_version (tag/Cargo.toml mismatch)" >&2
  exit 1
fi

name="crabagent-${version}-${target}"
stage="$out/$name"
archive="$out/$name.tar.gz"
bin="$target_dir/$target/release/crabagent"
build_cmd="cargo build --release --locked --target $target -p sandcrab-agent --bin crabagent --no-default-features --features host-sandbox"

if [ "$dry_run" = 1 ]; then
  cat <<EOF
version:  $version
target:   $target
host:     $host_os $host_arch
build:    RUSTFLAGS='-C target-feature=+crt-static' $build_cmd
archive:  $archive (+ .sha256)
layout:
  $name/crabagent
  $name/LICENSE
EOF
  exit 0
fi

if ! rustup target list --installed | grep -qx "$target"; then
  echo "missing Rust target $target: rustup target add $target" >&2
  exit 1
fi

# `ring` compiles C for the target: point the cc crate at musl-gcc unless the caller chose a
# compiler (musl-tools ships musl-gcc; the host gcc would pull in glibc headers).
cc_var="CC_$(echo "$target" | tr '-' '_')"
if [ -z "${!cc_var:-}" ]; then
  command -v musl-gcc >/dev/null 2>&1 || { echo "error: musl-gcc not found (install musl-tools)" >&2; exit 1; }
  export "$cc_var=musl-gcc"
fi
echo "cc: ${!cc_var} ($cc_var)" >&2

# Static CRT for musl is the Rust default; set it explicitly so a user RUSTFLAGS cannot drop it.
export RUSTFLAGS="${RUSTFLAGS:-} -C target-feature=+crt-static"
# shellcheck disable=SC2086 # build_cmd is a fixed word list
$build_cmd >&2

[ -x "$bin" ] || { echo "error: missing build output $bin" >&2; exit 1; }
# GNU file: "static-pie linked" (musl-gcc) or "statically linked".
if ! file -L "$bin" | grep -qE 'static(ally|-pie)? linked'; then
  echo "error: $bin is not statically linked: $(file -L "$bin")" >&2
  exit 1
fi
if file -L "$bin" | grep -q 'interpreter'; then
  echo "error: $bin names a dynamic interpreter: $(file -L "$bin")" >&2
  exit 1
fi
got="$("$bin" --version)"
if [ "$got" != "crabagent $version" ]; then
  echo "error: $bin --version printed '$got', expected 'crabagent $version'" >&2
  exit 1
fi

# Only ever remove our own staging dir and archive.
rm -rf "$stage" "$archive" "$archive.sha256"
mkdir -p "$stage"
# Fixed modes whatever the umask or a setgid parent: g-s needs saying (GNU chmod keeps a
# directory's setgid bit under a numeric mode).
chmod u=rwx,go=rx,g-s "$stage"
cp "$bin" "$stage/crabagent"
chmod 0755 "$stage/crabagent"
cp LICENSE "$stage/LICENSE"
chmod 0644 "$stage/LICENSE"

# GNU tar (Linux, checked above): root-owned entries instead of the build user's uid/gid.
(cd "$out" && tar --owner=0 --group=0 --numeric-owner -czf "$name.tar.gz" "$name")
(cd "$out" && sha256sum "$name.tar.gz" >"$name.tar.gz.sha256")
bin_sha="$(sha256sum "$stage/crabagent" | cut -d' ' -f1)"
rm -rf "$stage"

echo "archive:       $archive"
echo "sha256:        $(cut -d' ' -f1 "$archive.sha256")"
echo "binary sha256: $bin_sha  ($name/crabagent)"
