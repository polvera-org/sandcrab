#!/usr/bin/env python3
"""Find the team slug the registry path needs, when the token may not read the team.

Candidates come from the project record (deployment and alias host names, the creator's name);
each is tried against the registry until one is not refused as `invalid team slug`. Nothing is
printed but counts and status codes. A match is stored for the other scripts (state.json,
outside the repository).
"""

import base64
import json
import os
import re
import subprocess
import sys
import urllib.error
import urllib.request

OUT = os.environ["VC_OUT"]
TEAM, PROJECT, TOKEN = (os.environ[k] for k in ("VERCEL_TEAM_ID", "VERCEL_PROJECT_ID", "VERCEL_TOKEN"))


def get(url, headers):
    req = urllib.request.Request(url, headers=headers)
    try:
        with urllib.request.urlopen(req, timeout=30) as r:
            return r.status, r.read()
    except urllib.error.HTTPError as e:
        return e.code, e.read()


status, body = get("https://api.vercel.com/v9/projects/%s?teamId=%s" % (PROJECT, TEAM), {"Authorization": "Bearer " + TOKEN})
if status != 200:
    sys.exit("project lookup: %s" % status)
project = json.loads(body)
name = project["name"]
text = json.dumps(project)
candidates = []
for host in set(re.findall(r"[a-z0-9-]+\.vercel\.app", text)):
    label = host.split(".")[0]
    if label.startswith(name + "-"):
        rest = label[len(name) + 1 :]
        parts = rest.split("-")
        candidates += ["-".join(parts[i:]) for i in range(len(parts))]
for user in set(re.findall(r'"username": "([^"]+)"', text)):
    candidates += [user, user + "s-projects", user + "-projects"]
candidates = list(dict.fromkeys(c for c in candidates if c))
print("project record: %d host names, %d candidates" % (len(set(re.findall(r"[a-z0-9-]+\.vercel\.app", text))), len(candidates)))

auth = {"Authorization": "Basic " + base64.b64encode(("%s:%s" % (TEAM, TOKEN)).encode()).decode()}
for cand in candidates:
    status, body = get("https://vcr.vercel.com/v2/%s/%s/sc-contract-crabd/tags/list" % (cand, name), auth)
    code = ""
    try:
        code = json.loads(body)["error"]["code"]
    except Exception:
        pass
    if code != "NAME_INVALID" and status != 400:
        print("a candidate was accepted as a slug: status %s %s" % (status, code))
        state = json.load(open(os.path.join(OUT, "state.json")))
        state.setdefault("exact", {}).update({"<TEAM_SLUG>": cand, "<PROJECT_SLUG>": name})
        json.dump(state, open(os.path.join(OUT, "state.json"), "w"), indent=1)
        break
else:
    print("no candidate accepted")
