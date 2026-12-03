#!/bin/sh
# A real 429, cheaply: DELETE has its own bucket of 20 per second, and a DELETE of a name that
# does not exist counts against it. So 30 of them at once, one time: nothing is created,
# nothing is spent, and the bucket is full again a second later.
D=$(dirname "$0")
O=${VC_OUT:-$D/out}
i=0
while [ $i -lt 30 ]; do
  python3 "$D/vc.py" "burst-$i" DELETE "/v2/sandboxes/sc-contract-missing-$i?projectId={project}" --quiet >/dev/null &
  i=$((i + 1))
done
wait
python3 -c 'import json,sys,glob,collections,shutil
o=sys.argv[1]; c=collections.Counter(); first=None
for p in sorted(glob.glob(o+"/clean/burst-*.json")):
    d=json.load(open(p)); s=d["response"]["status"]; c[s]+=1
    if s==429 and first is None: first=p
print("statuses:", dict(c))
if first:
    shutil.copy(first, o+"/clean/err-429-delete-burst.json")
    d=json.load(open(first)); print(json.dumps(d["response"]["headers"])); print(json.dumps(d["response"]["body"])); print("header names:", d["response"]["header_names"])' "$O"
rm -f "$O"/clean/burst-*.json "$O"/raw/burst-*.json
