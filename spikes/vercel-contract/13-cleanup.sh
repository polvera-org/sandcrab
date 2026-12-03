#!/bin/sh
# Delete sandbox 2 (stopped by its timeout), then list everything in the project and count what
# this spike left behind and what is still running. Both counts must be 0.
D=$(dirname "$0")
O=${VC_OUT:-$D/out}
vc() { python3 "$D/vc.py" "$@" --quiet; }
vc delete-after-timeout DELETE '/v2/sandboxes/{b.name}?projectId={project}'
vc final-list-own GET '/v2/sandboxes?project={project}&namePrefix=sc-contract-&sortBy=name&limit=50'
vc final-list-all GET '/v2/sandboxes?project={project}&limit=50'
python3 -c 'import json,sys,collections
o=sys.argv[1]
own=json.load(open(o+"/raw/final-list-own.json"))["exchange"]["response"]["body"]
al=json.load(open(o+"/raw/final-list-all.json"))["exchange"]["response"]["body"]
print("sandboxes of this spike still listed:", len(own["sandboxes"]))
print("all sandboxes in the project by status:", dict(collections.Counter(s["status"] for s in al["sandboxes"])), "more pages:", al["pagination"]["next"] is not None)
print("not stopped:", sum(1 for s in al["sandboxes"] if s["status"] != "stopped"))' "$O"
