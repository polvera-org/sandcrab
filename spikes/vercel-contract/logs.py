#!/usr/bin/env python3
"""Print what a streamed command printed, and the response of a plain call: logs.py NAME..."""

import json
import os
import sys

OUT = os.environ.get("VC_OUT", os.path.join(os.path.dirname(os.path.abspath(__file__)), "out"))
for name in sys.argv[1:]:
    with open(os.path.join(OUT, "clean", name + ".json")) as f:
        d = json.load(f)
    body = d["response"]["body"]
    print("== %s [%s]" % (name, d["response"]["status"]))
    if not isinstance(body, list):
        if d["request"].get("body") is not None:
            print("   req: " + json.dumps(d["request"]["body"]))
        print("   " + json.dumps(body))
        continue
    out = {"stdout": "", "stderr": ""}
    code = None
    for line in body:
        if "command" in line:
            code = line["command"].get("exitCode")
        elif line.get("stream") in out:
            out[line["stream"]] += line["data"]
        else:
            print("   " + json.dumps(line))
    for stream, text in out.items():
        for row in text.splitlines():
            print("   %s| %s" % (stream[3:], row))
    print("   exit %s" % code)
