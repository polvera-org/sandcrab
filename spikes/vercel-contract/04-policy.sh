#!/bin/sh
# Sandbox 1 of 5, continued: network policy on a running session, each followed by a probe
# from inside. Answers "can allow-all be combined with denied CIDRs".
D=$(dirname "$0")
vc() { python3 "$D/vc.py" "$@" --quiet; }
S='/v2/sandboxes/sessions/{a.session}'
PROBE='for u in https://example.com https://1.1.1.1 https://1.0.0.1 http://example.com http://169.254.169.254/latest/meta-data/ http://169.254.0.1/; do printf "%s -> " "$u"; curl -m 4 -sS -o /dev/null -w "%{http_code}" "$u" 2>&1 | tr "\n" " "; echo; done'
probe() {
  python3 -c 'import json,sys; print(json.dumps({"command":"sh","args":["-c",sys.argv[1]],"wait":True,"logs":True}))' "$PROBE" >"${VC_OUT:-$D/out}/probe.json"
  vc "$1" POST "$S/cmd" --json "$(cat "${VC_OUT:-$D/out}/probe.json")" --stream --max-time 90
}
step() { # step <name> <policy json>
  vc "policy-$1" POST "$S/network-policy" --json "$2"
  sleep 2
  probe "policy-$1-probe"
}

case "$1" in
1)
  probe policy-created-deny-all-probe
  step allow-all '{"mode":"allow-all"}'
  step allow-all-with-denied-cidrs-legacy '{"mode":"allow-all","deniedCIDRs":["1.1.1.1/32","169.254.0.0/16"]}'
  step subnets-deny-only '{"subnets":{"deny":["1.1.1.1/32","169.254.0.0/16"]}}'
  ;;
2)
  step allow-star-with-subnets-deny '{"allow":["*"],"subnets":{"deny":["1.1.1.1/32","169.254.0.0/16"]}}'
  step custom-legacy-denied-cidrs '{"mode":"custom","deniedCIDRs":["1.1.1.1/32","169.254.0.0/16"]}'
  step allow-domains '{"allow":["example.com","*.example.org"]}'
  step empty-object '{}'
  step deny-all '{"mode":"deny-all"}'
  ;;
esac
