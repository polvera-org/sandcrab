#!/bin/sh
# Error bodies that need no sandbox. Run with the credentials in the environment:
#   (set -a; . <env file>; set +a; sh 01-errors.sh)
D=$(dirname "$0")
vc() { python3 "$D/vc.py" "$@" --quiet; }

vc err-403-invalid-token GET '/v2/sandboxes?project={project}' --auth bad
vc err-403-missing-token GET '/v2/sandboxes?project={project}' --auth none
vc list GET '/v2/sandboxes?project={project}&limit=5'
vc err-404-session GET '/v2/sandboxes/sessions/sbx_doesnotexist'
vc err-404-sandbox-name GET '/v2/sandboxes/sc-contract-missing?projectId={project}'
vc err-404-stop-session POST '/v2/sandboxes/sessions/sbx_doesnotexist/stop'
vc err-404-delete-name DELETE '/v2/sandboxes/sc-contract-missing?projectId={project}'
# Which create paths exist: an empty body is refused before anything is created.
for v in v1 v2 v3 v4; do
  vc "err-create-$v-empty-body" POST "/$v/sandboxes" --json "{}" --save "probe-$v"
done
BAD='{"projectId":"{project}","timeout":1,"resources":{"vcpus":3},"bogusField":true}'
vc err-400-create-v2-invalid POST /v2/sandboxes --json "$BAD" --save probe-bad
vc err-400-create-v3-invalid POST /v3/sandboxes --json "$BAD" --save probe-bad
# An image that does not exist in the registry.
IMG='{"projectId":"{project}","image":"sc-contract-no-such-repo:latest","timeout":60000,"resources":{"vcpus":1},"persistent":false}'
vc err-create-v2-image-missing POST /v2/sandboxes --json "$IMG" --save probe-img
vc err-create-v3-image-missing POST /v3/sandboxes --json "$IMG" --save probe-img
