#!/usr/bin/env python3
"""Second vantage point for the idle test, for a host without Node: open a WebSocket on the port
URL, send nothing, report when and how it ends.

    ws-idle.py <conn-file> <path> <max-secs>

<conn-file> is the one ws-probe.mjs reads; neither value in it is printed.
"""

import base64
import os
import socket
import ssl
import sys
import time
from urllib.parse import urlparse

conn_file, path, max_secs = sys.argv[1], sys.argv[2], float(sys.argv[3])
host = urlparse(open(conn_file).read().split()[0]).netloc
raw = socket.create_connection((host, 443), timeout=20)
sock = ssl.create_default_context().wrap_socket(raw, server_hostname=host)
key = base64.b64encode(os.urandom(16)).decode()
sock.sendall(("GET %s HTTP/1.1\r\nHost: %s\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: %s\r\nSec-WebSocket-Version: 13\r\n\r\n" % (path, host, key)).encode())
head = sock.recv(4096).decode("latin1")
print("upgrade status:", head.split()[1], flush=True)
t0 = time.time()
sock.settimeout(max_secs)
try:
    data = sock.recv(4096)
    how = "tcp-fin" if not data else "data: first byte 0x%02x, %d bytes, close code %s" % (
        data[0], len(data), int.from_bytes(data[2:4], "big") if data[0] == 0x88 and len(data) >= 4 else None)
except socket.timeout:
    how = "still open"
except OSError as e:
    how = "error: %s" % type(e).__name__
print("after %.1f s idle: %s" % (time.time() - t0, how), flush=True)
