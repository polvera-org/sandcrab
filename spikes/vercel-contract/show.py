#!/usr/bin/env python3
"""Print sanitized exchanges compactly: show.py [--full] NAME..."""

import json
import os
import sys

OUT = os.environ.get("VC_OUT", os.path.join(os.path.dirname(os.path.abspath(__file__)), "out"))
args = sys.argv[1:]
full = "--full" in args
for name in (a for a in args if a != "--full"):
    with open(os.path.join(OUT, "clean", name + ".json")) as f:
        d = json.load(f)
    q, r = d["request"], d["response"]
    body = json.dumps(r["body"], indent=1 if full else None)
    print("== %s: %s %s" % (name, q["method"], q["path"]))
    if q.get("body") is not None:
        print("   req:", json.dumps(q["body"]))
    print("   %s %s" % (r["status"], json.dumps(r["headers"])))
    print("   " + (body if full else body[:1200]))
