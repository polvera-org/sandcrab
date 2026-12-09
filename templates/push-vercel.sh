#!/usr/bin/env bash
# Push a template image for the Vercel Sandbox backend (`crabd = "image"`): one layer on top of
# the PINNED template image that adds the PINNED static crabd at /opt/sandcrab/crabd, for
# linux/amd64 (the only platform the provider boots), pushed to the provider's registry.
#
#   templates/push-vercel.sh --repo vcr.vercel.com/<team-slug>/<project>/sandcrab-base \
#       --crabd target/x86_64-unknown-linux-musl/release/crabd --crabd-sha256 <64 hex> base
#
# Options:
#   --repo REPO          The registry repository, without tag or digest (required). The provider's
#                        form is vcr.vercel.com/<team-slug>/<project>/<name>; ids are refused there
#   --crabd PATH         A static linux/amd64 crabd from the same build as sandcrab (required:
#                        scripts/build-crabd.sh x86_64 prints its path and SHA-256)
#   --crabd-sha256 HEX   Its pin (required). A file with another SHA-256 is refused
#   --tag TAG            The tag pushed (default: <template version>-<first 12 hex of the crabd pin>)
#   --keep-local         Keep the local image after the push (default: remove it)
#
# Needs: docker with buildx, logged in to the registry first (`vercel vcr login docker`), and the
# template image built and pinned for linux/amd64 on this host:
#   templates/build.sh --platform linux/amd64 <template>
# The pin (docs/template-pins.md) is what makes the base trustworthy here: an image that has no
# host-local pin, or whose local ID is not the pin, is refused; nothing is pulled.
#
# Prints the pushed reference and the config's `[vercel.images.<template>]` entry: the image by
# registry digest and its ENV. The entry copies the image's whole ENV, so it is safe to commit only
# when the image sets no secret in ENV: secrets belong in the caller's env, not in the image.
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
arch=amd64
platform=linux/amd64
crabd_dest=/opt/sandcrab/crabd

die() { echo "push-vercel: $*" >&2; exit 1; }

repo="" crabd="" crabd_pin="" tag="" keep_local=0 template=""
while [[ $# -gt 0 ]]; do
  case "$1" in
    --repo) [[ $# -ge 2 ]] || die "--repo needs a value"; repo="$2"; shift ;;
    --crabd) [[ $# -ge 2 ]] || die "--crabd needs a value"; crabd="$2"; shift ;;
    --crabd-sha256) [[ $# -ge 2 ]] || die "--crabd-sha256 needs a value"; crabd_pin="$2"; shift ;;
    --tag) [[ $# -ge 2 ]] || die "--tag needs a value"; tag="$2"; shift ;;
    --keep-local) keep_local=1 ;;
    -h|--help) sed -n '2,27p' "$0"; exit 0 ;;
    -*) die "unknown option: $1" ;;
    *) [[ -z "$template" ]] || die "one template at a time"; template="$1" ;;
  esac
  shift
done
[[ -n "$template" ]] || die "name a template (e.g. base)"
[[ -n "$repo" ]] || die "--repo is required (vcr.vercel.com/<team-slug>/<project>/<name>)"
[[ -n "$crabd" ]] || die "--crabd is required (scripts/build-crabd.sh x86_64)"
[[ -n "$crabd_pin" ]] || die "--crabd-sha256 is required: an unpinned crabd is never pushed"

[[ "$template" =~ ^[a-z0-9][a-z0-9_-]*$ ]] || die "bad template name: $template"
[[ "$repo" =~ ^[a-z0-9.-]+(:[0-9]+)?(/[a-z0-9]+([._-][a-z0-9]+)*)+$ ]] \
  || die "bad repository (no tag, no digest, lowercase): $repo"
[[ "$crabd_pin" =~ ^[0-9a-f]{64}$ ]] || die "--crabd-sha256 is not 64 lowercase hex digits"

# --- the template and its host-local pin -----------------------------------------------------
manifest="$here/$template/sandcrab.toml"
[[ -f "$manifest" ]] || die "unknown template: $template"
version="$(awk '/^\[/ { t = ($0 == "[template]") } t && /^version = "/ { gsub(/^version = "|"$/, ""); print; exit }' "$manifest")"
[[ "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+([-+][0-9A-Za-z.+-]+)?$ ]] || die "$manifest: no valid version"
[[ -n "$tag" ]] || tag="${version}-${crabd_pin:0:12}"
[[ "$tag" =~ ^[A-Za-z0-9_][A-Za-z0-9._-]{0,127}$ ]] || die "bad tag: $tag"

# Same resolution as templates/build.sh and sandcrab-core `pins::default_pins_dir`.
if [[ -n "${SANDCRAB_TEMPLATE_PINS:-}" ]]; then
  pins_dir="$SANDCRAB_TEMPLATE_PINS"
else
  pins_dir="${SANDCRAB_HOME:-${HOME:?HOME or SANDCRAB_HOME must be set}/.sandcrab}/template-pins"
fi
pin_file="$pins_dir/$template/$version/$arch.json"
[[ -f "$pin_file" ]] || die "template \`$template\` $version has no host-local pin for $arch ($pin_file):
  an unpinned image is never pushed. Build and pin it: templates/build.sh --platform $platform $template"
# One "key": "value" per line, as templates/build.sh and `sandcrab template pin` write it.
pin_value() {
  sed -n -E "s/^[[:space:]]*\"$1\"[[:space:]]*:[[:space:]]*\"([^\"]*)\".*/\\1/p" "$pin_file" | head -n 1
}
pin_id="$(pin_value image_id)"
base_image="$(pin_value image)"
[[ "$pin_id" =~ ^sha256:[0-9a-f]{64}$ ]] || die "$pin_file: no valid image_id"
[[ "$base_image" =~ ^[A-Za-z0-9./:@_-]+$ ]] || die "$pin_file: no valid image"
[[ "$(pin_value template)" == "$template" && "$(pin_value version)" == "$version" && "$(pin_value arch)" == "$arch" ]] \
  || die "$pin_file is for another template, version or arch"

# The local image must be the pinned one, for linux/amd64.
check_base() {
  local got
  got="$(docker image inspect --format '{{.Id}} {{.Os}}/{{.Architecture}}' "$base_image" 2>/dev/null)" \
    || die "the pinned image $base_image is not on this host: templates/build.sh --platform $platform $template"
  [[ "$got" == "$pin_id $platform" ]] \
    || die "$base_image is \`$got\`, the pin is \`$pin_id $platform\` (rebuild and re-pin: templates/build.sh --platform $platform $template)"
}
check_base

# --- crabd -------------------------------------------------------------------------------------
[[ -f "$crabd" ]] || die "crabd: $crabd is not a file"
if command -v sha256sum >/dev/null 2>&1; then
  crabd_sha="$(sha256sum "$crabd" | cut -d' ' -f1)"
else
  crabd_sha="$(shasum -a 256 "$crabd" | cut -d' ' -f1)"
fi
[[ "$crabd_sha" == "$crabd_pin" ]] || die "crabd $crabd has SHA-256 $crabd_sha, the pin is $crabd_pin: refused"
# ELF, 64-bit, e_machine 62 (x86-64): the only architecture the provider boots.
[[ "$(od -An -tx1 -N5 "$crabd" | tr -d ' \n')" == "7f454c4602" ]] || die "crabd is not a 64-bit ELF binary"
[[ "$(od -An -tx1 -j18 -N2 "$crabd" | tr -d ' \n')" == "3e00" ]] || die "crabd is not an x86_64 binary"

# --- build: one layer --------------------------------------------------------------------------
ctx="$(mktemp -d "${TMPDIR:-/tmp}/sandcrab-push-vercel.XXXXXX")"
local_ref="$repo:$tag"
built=0
cleanup() {
  rm -rf "$ctx"
  if [[ $keep_local -eq 0 && $built -eq 1 ]]; then
    docker image rm "$local_ref" >/dev/null 2>&1 || true
  fi
}
trap cleanup EXIT
cp "$crabd" "$ctx/crabd"
cat > "$ctx/Dockerfile" <<EOF
FROM $base_image
COPY --chmod=0755 crabd $crabd_dest
LABEL org.sandcrab.template="$template" \\
      org.sandcrab.template.version="$version" \\
      org.sandcrab.template.image-id="$pin_id" \\
      org.sandcrab.crabd.sha256="$crabd_pin"
EOF

echo ">>> building $local_ref ($platform) on $base_image ($pin_id)" >&2
# --provenance/--sbom off: an attestation would turn the push into an index the provider does
# not need, and embed build times.
docker build --pull=false --provenance=false --sbom=false --platform "$platform" \
  -t "$local_ref" "$ctx" >&2
built=1
# The tag could have moved while the build ran.
check_base

base_layers="$(docker image inspect --format '{{len .RootFS.Layers}}' "$base_image")"
new_layers="$(docker image inspect --format '{{len .RootFS.Layers}}' "$local_ref")"
[[ "$new_layers" -eq $((base_layers + 1)) ]] \
  || die "expected one layer on the template image, got $((new_layers - base_layers))"
[[ "$(docker image inspect --format '{{.Os}}/{{.Architecture}}' "$local_ref")" == "$platform" ]] \
  || die "the built image is not $platform"
# The image's ENV, one JSON string per entry: the provider starts commands without it (crabd
# prepare clears the environment), so the config carries it next to the digest. A JSON
# string is a valid TOML basic string.
image_env="$(docker image inspect --format '{{range .Config.Env}}{{json .}}{{"\n"}}{{end}}' "$local_ref")" \
  || die "could not read the ENV of $local_ref"
while IFS= read -r entry; do
  [[ -z "$entry" || "$entry" =~ ^\"[^=\"]+=.*\"$ ]] || die "unexpected ENV entry in $local_ref: $entry"
done <<< "$image_env"

# --- push ------------------------------------------------------------------------------------------
echo ">>> pushing $local_ref" >&2
push_log="$ctx/push.log"
if ! docker push "$local_ref" > "$push_log" 2>&1; then
  tail -n 20 "$push_log" >&2
  die "push failed (logged in? vercel vcr login docker)"
fi
digest="$(sed -n -E "s/^${tag//./\\.}: digest: (sha256:[0-9a-f]{64}) .*/\\1/p" "$push_log" | tail -n 1)"
[[ "$digest" =~ ^sha256:[0-9a-f]{64}$ ]] || { tail -n 5 "$push_log" >&2; die "no digest in the push output"; }

# The provider resolves a bare repository name against the project of the config's token;
# the team-scoped form (with or without the registry host) names the project itself.
name="${repo##*/}"
cat <<EOF
pushed:     $local_ref
digest:     $digest
reference:  $repo@$digest
crabd:      $crabd_dest (sha256 $crabd_pin)
base:       $base_image ($pin_id)

The image is usable once the registry reports it Ready (vercel vcr image ls $name); a create
before that is refused with image_not_ready. For the server config (crabd = "image"), with
the image's ENV, which commands get under the caller's env:

[vercel.images.$template]
image = "$name@$digest"
EOF
if [[ -z "$image_env" ]]; then
  echo 'env = []'
else
  echo 'env = ['
  while IFS= read -r entry; do
    [[ -z "$entry" ]] || echo "  $entry,"
  done <<< "$image_env"
  echo ']'
fi
