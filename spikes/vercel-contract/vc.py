#!/usr/bin/env python3
"""Provider contract spike: one REST call through curl, captured and sanitized.

    vc.py NAME METHOD PATH [--json BODY] [--file PATH --ctype TYPE] [--header K:V]...
          [--auth good|bad|none] [--no-team] [--save ALIAS] [--stream] [--max-time SECS]

Credentials come from the environment (VERCEL_TOKEN, VERCEL_TEAM_ID, VERCEL_PROJECT_ID); source
the env file in the same command and never print it. PATH and BODY may use {project}, {team} and
{ALIAS.session}, {ALIAS.name} for values saved by an earlier --save.

Two files are written beneath $VC_OUT (default: ./out, which is git-ignored):
  raw/NAME.json     the real exchange minus the token (0600; never commit, never print)
  clean/NAME.json   the sanitized exchange: what may become a fixture
Only the sanitized exchange is printed.
"""

import argparse
import json
import os
import re
import subprocess
import sys
import tempfile

BASE = "https://api.vercel.com"
OUT = os.environ.get("VC_OUT", os.path.join(os.path.dirname(os.path.abspath(__file__)), "out"))
STATE = os.path.join(OUT, "state.json")

# Response headers worth keeping. Everything else (request ids, cache and edge headers) is dropped.
KEEP_HEADERS = re.compile(r"^(content-type|content-length|retry-after|x-ratelimit-.*|www-authenticate|allow)$")


def load_state():
    try:
        with open(STATE) as f:
            return json.load(f)
    except FileNotFoundError:
        return {}


def save_state(state):
    fd = os.open(STATE, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    with os.fdopen(fd, "w") as f:
        json.dump(state, f, indent=1)


def substitute(text, state):
    text = text.replace("{project}", os.environ["VERCEL_PROJECT_ID"]).replace("{team}", os.environ["VERCEL_TEAM_ID"])
    for alias, vals in state.get("aliases", {}).items():
        for key, val in vals.items():
            if isinstance(val, str):
                text = text.replace("{%s.%s}" % (alias, key), val)
    return text


def sanitizer(state):
    """Returns a function that replaces every secret, id, name and URL with a stable placeholder."""
    exact = [
        (os.environ.get("VERCEL_TOKEN", ""), "<TOKEN>"),
        (os.environ.get("VERCEL_TEAM_ID", ""), "<TEAM_ID>"),
        (os.environ.get("VERCEL_PROJECT_ID", ""), "<PROJECT_ID>"),
    ]
    for key, val in state.get("exact", {}).items():
        exact.append((val, key))
    for alias, vals in state.get("aliases", {}).items():
        for key, val in vals.items():
            if key == "session":
                exact.append((val, "<SESSION_ID>"))
            elif key == "name":
                exact.append((val, "<SANDBOX_NAME>"))
            elif key == "hosts":
                for host in val:
                    exact.append((host, "<PORT_HOST>"))
            elif key == "subdomains":
                for sub in val:
                    exact.append((sub, "<PORT_SUBDOMAIN>"))
    exact = sorted(((a, b) for a, b in exact if a), key=lambda p: -len(p[0]))
    patterns = [
        (re.compile(r"Bearer\s+\S+"), "<AUTHORIZATION>"),
        (re.compile(r"team_[A-Za-z0-9]+"), "<TEAM_ID>"),
        (re.compile(r"prj_[A-Za-z0-9]+"), "<PROJECT_ID>"),
        (re.compile(r"[A-Za-z0-9.-]+\.vercel\.run"), "<PORT_HOST>"),
        (re.compile(r"[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[a-z]{2,}"), "<EMAIL>"),
        # Any other provider id: keep its prefix, mask the rest.
        (re.compile(r"\b([a-z]{2,8})_[A-Za-z0-9]{16,}\b"), r"\1_<ID>"),
        (re.compile(r"\b[a-z]+-[a-z]+-[a-z]+-[A-Za-z0-9]{6}\b"), "<SANDBOX_NAME>"),
        (re.compile(r"sha256:[0-9a-f]{64}"), "sha256:<DIGEST>"),
        (re.compile(r"\b(?=[A-Za-z]*\d)(?=\d*[A-Za-z])[A-Za-z0-9]{24,}\b"), "<OPAQUE>"),
    ]

    def clean(text):
        for a, b in exact:
            text = text.replace(a, b)
        for rx, rep in patterns:
            text = rx.sub(rep, text)
        return text

    return clean


def parse_headers(raw):
    status, headers = None, {}
    for line in raw.splitlines():
        if line.startswith("HTTP/"):
            status, headers = int(line.split()[1]), {}
        elif ":" in line:
            k, v = line.split(":", 1)
            headers[k.strip().lower()] = v.strip()
    return status, headers


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("name")
    ap.add_argument("method")
    ap.add_argument("path")
    ap.add_argument("--json")
    ap.add_argument("--file")
    ap.add_argument("--ctype", default="application/octet-stream")
    ap.add_argument("--header", action="append", default=[])
    ap.add_argument("--auth", choices=["good", "bad", "none"], default="good")
    ap.add_argument("--no-team", action="store_true")
    ap.add_argument("--save")
    ap.add_argument("--stream", action="store_true", help="body is NDJSON")
    ap.add_argument("--max-time", default="60")
    ap.add_argument("--quiet", action="store_true")
    a = ap.parse_args()

    os.makedirs(os.path.join(OUT, "raw"), mode=0o700, exist_ok=True)
    os.makedirs(os.path.join(OUT, "clean"), exist_ok=True)
    state = load_state()

    path = substitute(a.path, state)
    if not a.no_team:
        path += ("&" if "?" in path else "?") + "teamId=" + os.environ["VERCEL_TEAM_ID"]
    req_headers = {}
    body_desc = None
    cfg = ['url = "%s%s"' % (BASE, path), 'request = "%s"' % a.method, "silent", "show-error", "max-time = %s" % a.max_time]
    if a.auth == "good":
        cfg.append('header = "Authorization: Bearer %s"' % os.environ["VERCEL_TOKEN"])
        req_headers["authorization"] = "<AUTHORIZATION>"
    elif a.auth == "bad":
        cfg.append('header = "Authorization: Bearer invalid-token-for-the-contract-spike"')
        req_headers["authorization"] = "<INVALID_AUTHORIZATION>"
    tmp_body = None
    if a.json is not None:
        body = substitute(a.json, state)
        json.loads(body)
        tmp_body = tempfile.NamedTemporaryFile("w", delete=False)
        tmp_body.write(body)
        tmp_body.close()
        cfg += ['header = "Content-Type: application/json"', 'data-binary = "@%s"' % tmp_body.name]
        req_headers["content-type"] = "application/json"
        body_desc = json.loads(body)
    elif a.file:
        cfg += ['header = "Content-Type: %s"' % a.ctype, 'data-binary = "@%s"' % a.file]
        req_headers["content-type"] = a.ctype
        body_desc = "<%d bytes: %s>" % (os.path.getsize(a.file), os.path.basename(a.file))
    for h in a.header:
        k, v = h.split(":", 1)
        v = substitute(v.strip(), state)
        cfg.append('header = "%s: %s"' % (k, v))
        req_headers[k.lower()] = v

    with tempfile.TemporaryDirectory() as td:
        hdr, out = os.path.join(td, "h"), os.path.join(td, "b")
        cfg += ['dump-header = "%s"' % hdr, 'output = "%s"' % out, 'write-out = "%{time_total}"']
        # The config goes over stdin, so the token is never in argv.
        r = subprocess.run(["curl", "-q", "--config", "-"], input="\n".join(cfg), capture_output=True, text=True)
        if tmp_body:
            os.unlink(tmp_body.name)
        if r.returncode != 0 and not os.path.exists(hdr):
            sys.exit("curl failed (%d): %s" % (r.returncode, sanitizer(state)(r.stderr)))
        status, headers = parse_headers(open(hdr, errors="replace").read())
        raw_body = open(out, "rb").read() if os.path.exists(out) else b""
        secs = r.stdout.strip()

    text = raw_body.decode("utf-8", "replace")
    parsed = None
    if a.stream:
        parsed = []
        for line in text.splitlines():
            if line.strip():
                try:
                    parsed.append(json.loads(line))
                except ValueError:
                    parsed.append({"<unparsed line>": line})
    else:
        try:
            parsed = json.loads(text) if text else None
        except ValueError:
            parsed = None

    first = parsed[0] if a.stream and parsed else parsed
    if a.save and isinstance(first, dict) and isinstance(first.get("command"), dict):
        state.setdefault("aliases", {}).setdefault(a.save, {})["cmd"] = first["command"].get("id", "")
        save_state(state)
    if a.save and isinstance(parsed, dict):
        vals = state.setdefault("aliases", {}).setdefault(a.save, {})
        session = parsed.get("session") or {}
        sandbox = parsed.get("sandbox") or {}
        if session.get("id"):
            vals["session"] = session["id"]
        if sandbox.get("name"):
            vals["name"] = sandbox["name"]
        routes = parsed.get("routes") or []
        if routes:
            vals["urls"] = {str(rt.get("port")): rt.get("url") for rt in routes}
            vals["hosts"] = [re.sub(r"^https?://", "", rt.get("url", "")).split("/")[0] for rt in routes]
            vals["subdomains"] = [rt.get("subdomain") for rt in routes if rt.get("subdomain")]
        save_state(state)

    exchange = {
        "request": {"method": a.method, "path": path, "headers": req_headers, "body": body_desc},
        "response": {
            "status": status,
            "headers": {k: v for k, v in sorted(headers.items()) if KEEP_HEADERS.match(k)},
            "body": parsed if parsed is not None else text,
        },
    }
    fd = os.open(os.path.join(OUT, "raw", a.name + ".json"), os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    with os.fdopen(fd, "w") as f:
        json.dump({"exchange": exchange, "all_response_headers": headers, "seconds": secs}, f, indent=1)

    clean = sanitizer(load_state())
    cleaned = json.loads(clean(json.dumps(exchange)))
    cleaned["response"]["header_names"] = sorted(headers.keys())
    with open(os.path.join(OUT, "clean", a.name + ".json"), "w") as f:
        json.dump(cleaned, f, indent=2, sort_keys=False)
        f.write("\n")
    if a.quiet:
        print("%s -> %s in %ss" % (a.name, status, secs))
    else:
        print(json.dumps(cleaned, indent=1))
        print("# %s -> %s in %ss" % (a.name, status, secs))


if __name__ == "__main__":
    main()
