#!/bin/sh
# Does the registry's HTTP API (OCI distribution) take the account token for a repository path?
# Read-only calls plus one upload session that is cancelled at once. Status codes and bodies only.
REG=https://vcr.vercel.com
T=${VC_REG_TEAM:-$VERCEL_TEAM_ID}
P=${VC_REG_PROJECT:-$VERCEL_PROJECT_ID}
REPO=${1:-sc-contract-crabd}
clean() { sed -e "s|$VERCEL_TEAM_ID|<TEAM_ID>|g" -e "s|$VERCEL_PROJECT_ID|<PROJECT_ID>|g" -e "s|$T|<TEAM>|g" -e "s|$P|<PROJECT>|g"; }
call() { # call <label> <method> <path>
  printf 'user = "%s:%s"\n' "$VERCEL_TEAM_ID" "$VERCEL_TOKEN" |
    curl -sS -q --config - -X "$2" -o ${TMPDIR:-/tmp}/vc-reg-body.$$ -D ${TMPDIR:-/tmp}/vc-reg-head.$$ -w "$1 -> %{http_code}\n" "$REG$3" | clean
  grep -iE '^(location|docker-upload-uuid|range|www-authenticate|content-type):' ${TMPDIR:-/tmp}/vc-reg-head.$$ | sed -E 's/^([A-Za-z-]+):.*/   header \1: present/'
  head -c 300 ${TMPDIR:-/tmp}/vc-reg-body.$$ | clean | sed 's/^/   /'; echo
  rm -f ${TMPDIR:-/tmp}/vc-reg-body.$$ ${TMPDIR:-/tmp}/vc-reg-head.$$
}
call 'tags of a managed image      ' GET /v2/vercel/sandbox/ubuntu/tags/list
call 'tags of our repository       ' GET "/v2/$T/$P/$REPO/tags/list"
call 'start a blob upload          ' POST "/v2/$T/$P/$REPO/blobs/uploads/"
# Pull side: the manifest of a public managed image, with the account token and without.
call 'manifest of a managed image  ' GET /v2/vercel/sandbox/ubuntu/manifests/latest
curl -sS -q -o /dev/null -w 'same, no credentials          -> %{http_code}\n' "$REG/v2/vercel/sandbox/ubuntu/manifests/latest"
