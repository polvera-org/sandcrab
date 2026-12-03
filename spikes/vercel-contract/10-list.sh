#!/bin/sh
# Listing: the prefix filter without its sort key, and cursor pagination.
D=$(dirname "$0")
O=${VC_OUT:-$D/out}
vc() { python3 "$D/vc.py" "$@" --quiet; }
vc err-400-list-prefix-without-sort GET '/v2/sandboxes?project={project}&namePrefix=sc-contract-&limit=10'
vc list-page-1 GET '/v2/sandboxes?project={project}&limit=1'
python3 -c 'import json,sys
o=sys.argv[1]
p=json.load(open(o+"/raw/list-page-1.json"))["exchange"]["response"]["body"]["pagination"]
print("count", p["count"], "next is", type(p["next"]).__name__, "of length", len(str(p["next"])), "numeric" if str(p["next"]).isdecimal() else "opaque")
s=json.load(open(o+"/state.json")); s.setdefault("aliases",{}).setdefault("page",{})["cursor"]=str(p["next"])
json.dump(s,open(o+"/state.json","w"),indent=1)' "$O"
vc list-page-2 GET '/v2/sandboxes?project={project}&limit=1&cursor={page.cursor}'
