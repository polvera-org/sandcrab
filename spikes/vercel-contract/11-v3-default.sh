#!/bin/sh
# Sandbox 3 of 5: create at /v3 without `image` (at /v2 that gave the legacy Amazon Linux
# runtime), look at who runs commands, then DELETE it while it is running.
D=$(dirname "$0")
W=${VC_OUT:-$D/out}/work
vc() { python3 "$D/vc.py" "$@" --quiet; }
S='/v2/sandboxes/sessions/{d.session}'
vc create-v3-no-image POST /v3/sandboxes --save d --json '{"projectId":"{project}","name":"sc-contract-d","timeout":120000,"resources":{"vcpus":1},"region":"iad1","networkPolicy":{"mode":"deny-all"},"persistent":false,"tags":{"sandcrab":"contract-spike"}}'
python3 -c 'import json,sys; print(json.dumps({"command":"sh","args":["-c",sys.argv[1]],"wait":True,"logs":True}))' \
  'id; echo "home=$HOME cwd=$(pwd)"; head -2 /etc/os-release; command -v sudo' >"$W/cmd.json"
vc v3-no-image-identity POST "$S/cmd" --json "$(cat "$W/cmd.json")" --stream
vc delete-while-running DELETE '/v2/sandboxes/{d.name}?projectId={project}'
sleep 3
vc session-get-after-delete-while-running GET "$S"
vc list-after-delete-while-running GET '/v2/sandboxes?project={project}&namePrefix=sc-contract-&sortBy=name&limit=10'
