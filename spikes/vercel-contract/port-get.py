#!/usr/bin/env python3
"""Plain HTTPS GET on the port URL: port-get.py <conn-file> [path]. Prints status, the names of
the response headers and the body; never the URL. The bridge answers `bridge ok pings=N`."""

import sys
import urllib.error
import urllib.request

url = open(sys.argv[1]).read().split()[0] + (sys.argv[2] if len(sys.argv) > 2 else "/")
try:
    with urllib.request.urlopen(url, timeout=20) as r:
        status, names, body = r.status, sorted(k.lower() for k in r.headers.keys()), r.read(400)
except urllib.error.HTTPError as e:
    status, names, body = e.code, sorted(k.lower() for k in e.headers.keys()), e.read(400)
except Exception as e:  # connection refused, reset, TLS failure
    status, names, body = type(e).__name__, [], str(getattr(e, "reason", e)).encode()[:200]
print(status, names)
print(body.decode("utf-8", "replace").strip())
