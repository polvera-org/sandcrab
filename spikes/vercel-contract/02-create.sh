#!/bin/sh
# Sandbox 1 of 5: the calls of design section 5.2, at /v2, with deny-all set at create.
# Validation errors first (nothing is created by a 4xx).
D=$(dirname "$0")
vc() { python3 "$D/vc.py" "$@" --quiet; }
body() {
  # body <name> <timeout ms> <vcpus> <extra json members, leading comma>
  printf '{"projectId":"{project}","name":"%s","ports":[8080],"timeout":%s,"resources":{"vcpus":%s},"region":"iad1","networkPolicy":{"mode":"deny-all"},"persistent":false,"tags":{"sandcrab":"contract-spike","sandcrab-instance":"0011223344556677"}%s}' "$1" "$2" "$3" "$4"
}

vc err-400-create-timeout-too-small POST /v2/sandboxes --json "$(body sc-contract-a 1 1 '')" --save a
vc err-400-create-vcpus-odd POST /v2/sandboxes --json "$(body sc-contract-a 300000 3 '')" --save a
vc err-400-create-tags-as-list POST /v2/sandboxes --json "$(body sc-contract-a 300000 1 '' | sed 's/"tags":{[^}]*}/"tags":["sandcrab"]/')" --save a
# Over the Hobby session limit (45 min). If the plan allowed it, this would be sandbox 1.
vc err-create-timeout-over-plan POST /v2/sandboxes --json "$(body sc-contract-a 2760000 1 '')" --save a
