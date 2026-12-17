#!/usr/bin/env python3
"""SIWC live probe: Sign in with ChatGPT for open-source applications, as agent "crab".

Throwaway spike for issue #142. Python 3 standard library only. Run with `python3 -I`.

What it does (docs: https://developers.openai.com/siwc/token-sharing-open-source):
  1. GET the OpenID discovery document (no auth) and record the relevant fields.
  2. Browser sign-in: authorize endpoint with client_id=dynamic_agent_client, agent_name_hint=crab,
     ext_agent_host_id, PKCE S256, state, nonce, resource. A loopback listener on 127.0.0.1
     accepts exactly one callback with the matching state (5 minute timeout). The issued
     client_id comes back in the callback; there is no separate registration call.
  3. Exchange the code at the token endpoint.
  4. GET /v1/models, then a streamed POST /v1/responses with one function tool, then a
     follow-up with function_call_output, then one refresh, then a matrix of request fields
     (the documented refused ones, plus the ones the crab client sends).
  5. Write sanitized JSON to ./out/. Tokens live in memory only, unless --save is given.

Nothing here runs without the account holder starting it. --dry-run and --self-test use no network.
"""

import argparse
import base64
import hashlib
import http.server
import json
import os
import platform
import re
import secrets
import socket
import stat
import sys
import threading
import time
import urllib.error
import urllib.parse
import urllib.request
import uuid
import webbrowser
from datetime import datetime, timezone

# ---- endpoints and constants, all from the docs (see RESULTS.md for the URLs) ----------------

ISSUER = "https://auth.openai.com"
AUTHORIZE_URL = ISSUER + "/api/accounts/authorize"
TOKEN_URL = ISSUER + "/api/accounts/oauth/token"
DISCOVERY_URL = ISSUER + "/.well-known/openid-configuration"
API_BASE = "https://api.openai.com/v1"
RESPONSES_URL = API_BASE + "/responses"
MODELS_URL = API_BASE + "/models"
REGISTRATION_CLIENT_ID = "dynamic_agent_client"
AGENT_NAME = "crab"
SCOPE = "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct"
REQUIRED_SCOPE = "chatgpt.tokens.use.direct"
CALLBACK_PATH = "/auth/callback"
CALLBACK_TIMEOUT_S = 300
HTTP_TIMEOUT_S = 120
USER_AGENT = "crab-siwc-probe/0 (spike)"
OUT_DIR = os.path.join(os.path.dirname(os.path.abspath(__file__)), "out")

TINY_PROMPT = "Reply with the single word: ok"

TIME_TOOL = {
    "type": "function",
    "name": "get_time",
    "description": "Return the current time for a timezone.",
    "parameters": {
        "type": "object",
        "properties": {"timezone": {"type": "string"}},
        "required": ["timezone"],
        "additionalProperties": False,
    },
    "strict": False,
}
TOOL_PROMPT = 'Call the function get_time with timezone "UTC". Do not answer in text.'

# Documented as refused (preview-limitations page), with benign values. `moderation`,
# `multi_agent` and `prompt` are documented too but their shapes are not, so they are not sent.
REFUSED_FIELDS = [
    ("max_output_tokens", 64),
    ("temperature", 0.2),
    ("metadata", {"probe": "siwc"}),
    ("truncation", "auto"),
    ("user", "probe"),
    ("previous_response_id", "resp_probe_nonexistent"),
    ("background", False),
    ("conversation", "conv_probe_nonexistent"),
    ("max_tool_calls", 1),
    ("prompt_cache_retention", "24h"),
    ("safety_identifier", "probe"),
    ("top_logprobs", 1),
    ("top_p", 0.9),
]
SYSTEM_ROLE_ITEM = {"type": "message", "role": "system", "content": "Be brief."}
DEVELOPER_ROLE_ITEM = {"type": "message", "role": "developer", "content": "Be brief."}

# Not documented either way; these are what the crab Responses client sends.
CLIENT_FIELDS = [
    ("instructions", "Be brief."),
    ("tool_choice", "auto"),
    ("parallel_tool_calls", True),
    ("reasoning.effort", {"effort": "low"}),
    ("reasoning.summary", {"summary": "auto"}),
    ("include", ["reasoning.encrypted_content"]),
    ("prompt_cache_key", "crab-siwc-probe"),
    ("store=true", None),
    ("stream=false", None),
]

# ---- sanitizer ---------------------------------------------------------------------------------
# Patterns are written with character classes so that this file itself carries no literal token
# prefixes (a plain grep over the spike directory stays clean).

SECRET_KEYS = {
    "access_token", "refresh_token", "id_token", "code_verifier", "client_secret",
    "authorization", "cookie", "set-cookie", "encrypted_content", "per_user_salt",
    "encrypted_auth_metadata", "id_token_hint", "login_hint",
}
PATTERNS = [
    (re.compile(r"ey[J][A-Za-z0-9_-]{5,}\.[A-Za-z0-9_-]{5,}\.[A-Za-z0-9_-]*"), "<jwt>"),
    (re.compile(r"Bearer\s+[^\s\"',]+", re.I), "Bearer <token>"),
    (re.compile(r"[\w.+-]+[\x40][\w-]+(?:\.[\w-]+)+"), "<email>"),
    (re.compile(r"\bs[k]-[A-Za-z0-9_-]{8,}"), "<api-key>"),
    (re.compile(r"\bacc[t]_[A-Za-z0-9]+"), "<account-id>"),
    (re.compile(r"\b(?:use[r]|or[g]|acco[u]nt)-[A-Za-z0-9]{6,}"), "<id>"),
    (re.compile(r"\boaia[p]p_[A-Za-z0-9_-]+"), "<client-id>"),
    (re.compile(r"urn:uuid:[0-9a-fA-F-]{36}"), "urn:uuid:<host-id>"),
    (re.compile(r"urn:ietf:params:oauth:jwk-thumbprint:[A-Za-z0-9_-]+"), "<host-id>"),
    (re.compile(r"\b[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}\b"), "<uuid>"),
    (re.compile(r"(?<![A-Za-z0-9_\-+/=.])[A-Za-z0-9_\-+/=.]{40,}(?![A-Za-z0-9_\-+/=.])"), "<opaque>"),
]
# Values of these keys skip the opaque-string rule (every other pattern still applies).
KEEP_KEYS = {"scope", "scopes", "model", "slug", "display_name", "type", "name", "id"}


class Sanitizer:
    """Replaces known secret values exactly, then applies the patterns and key rules."""

    def __init__(self):
        self.secrets = set()

    def add(self, value):
        if isinstance(value, str) and len(value) >= 6:
            self.secrets.add(value)

    def string(self, s, opaque=True):
        if s.startswith(("https://auth.openai.com", "https://api.openai.com", "https://platform.openai.com")):
            opaque = False  # the long endpoint URLs of the docs are not secrets
        for secret in sorted(self.secrets, key=len, reverse=True):
            s = s.replace(secret, "<secret>")
        for rx, repl in PATTERNS:
            if repl == "<opaque>" and not opaque:
                continue
            s = rx.sub(repl, s)
        return s

    def clean(self, obj, key=None):
        if isinstance(obj, dict):
            out = {}
            for k, v in obj.items():
                if isinstance(k, str) and k.lower() in SECRET_KEYS:
                    out[k] = "<redacted>"
                else:
                    out[k] = self.clean(v, k)
            return out
        if isinstance(obj, list):
            return [self.clean(v, key) for v in obj]
        if isinstance(obj, str):
            s = self.string(obj, opaque=not (key in KEEP_KEYS and len(obj) < 40))
            return s if len(s) <= 4000 else s[:4000] + "...<truncated>"
        return obj

    def leaks(self, text):
        """Return reasons the serialized output still looks unsafe (empty list: fine)."""
        found = [f"secret value still present ({len(s)} chars)" for s in self.secrets if s in text]
        strict = ("<jwt>", "<email>", "<api-key>", "<account-id>", "<client-id>")
        for rx in [rx for rx, repl in PATTERNS if repl in strict]:
            if rx.search(text):
                found.append("pattern still present: " + rx.pattern[:24])
        return found


# ---- helpers -----------------------------------------------------------------------------------

def b64url(b):
    return base64.urlsafe_b64encode(b).rstrip(b"=").decode("ascii")


def pkce_challenge(verifier):
    return b64url(hashlib.sha256(verifier.encode("ascii")).digest())


def new_pkce():
    verifier = b64url(secrets.token_bytes(48))
    return verifier, pkce_challenge(verifier)


def now_iso():
    return datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")


def parse_time(v):
    """A unix timestamp or an ISO 8601 string (the docs do not say which) as unix seconds, else None."""
    if isinstance(v, (int, float)):
        return float(v)
    if isinstance(v, str):
        try:
            return datetime.fromisoformat(v.replace("Z", "+00:00")).timestamp()
        except ValueError:
            return None
    return None


def jwt_claims(token):
    """Unverified claims of a JWT, or None. Signature verification needs a crypto library."""
    try:
        part = token.split(".")[1]
        part += "=" * (-len(part) % 4)
        claims = json.loads(base64.urlsafe_b64decode(part))
        return claims if isinstance(claims, dict) else None
    except Exception:
        return None


def authorize_params(client_id, redirect_uri, state, nonce, challenge, host_id, first_time):
    p = [("client_id", client_id), ("response_type", "code"), ("redirect_uri", redirect_uri),
         ("scope", SCOPE), ("resource", API_BASE), ("state", state), ("nonce", nonce),
         ("code_challenge_method", "S256"), ("code_challenge", challenge),
         ("ext_agent_host_id", host_id)]
    if first_time:
        p.append(("agent_name_hint", AGENT_NAME))
    return p


def authorize_url(params):
    return AUTHORIZE_URL + "?" + urllib.parse.urlencode(params, quote_via=urllib.parse.quote)


def token_request_form(client_id, code, verifier, redirect_uri):
    return [("grant_type", "authorization_code"), ("client_id", client_id), ("code", code),
            ("code_verifier", verifier), ("redirect_uri", redirect_uri), ("resource", API_BASE)]


def refresh_form(client_id, refresh_token):
    return [("grant_type", "refresh_token"), ("client_id", client_id),
            ("refresh_token", refresh_token), ("resource", API_BASE)]


def models_headers(token):
    return {"Authorization": "Bearer " + token, "Accept": "application/json", "User-Agent": USER_AGENT, "originator": AGENT_NAME}


def user_message(text):
    return {"role": "user", "content": text}


def base_body(model, input_items, **extra):
    body = {"model": model, "input": input_items, "store": False, "stream": True}
    body.update(extra)
    return body


def api_headers(token):
    return {"Authorization": "Bearer " + token, "Content-Type": "application/json",
            "Accept": "text/event-stream", "User-Agent": USER_AGENT, "originator": AGENT_NAME}


def probe_body(model, name, value):
    """The request body for one field of the matrix."""
    body = base_body(model, [user_message(TINY_PROMPT)])
    if name == "system role":
        body["input"] = [SYSTEM_ROLE_ITEM, user_message(TINY_PROMPT)]
    elif name == "developer role":
        body["input"] = [DEVELOPER_ROLE_ITEM, user_message(TINY_PROMPT)]
    elif name == "store=true":
        body["store"] = True
    elif name == "stream=false":
        body["stream"] = False
    elif name == "reasoning.effort":
        body["reasoning"] = value
    elif name == "reasoning.summary":
        body["reasoning"] = value
    elif name == "tool_choice" or name == "parallel_tool_calls":
        body["tools"] = [TIME_TOOL]
        body[name] = value
    else:
        body[name] = value
    return body


def agent_shape_body(model):
    """Everything the crab client would send, together."""
    return base_body(
        model, [user_message(TOOL_PROMPT)], instructions="Be brief.", tools=[TIME_TOOL],
        tool_choice="auto", parallel_tool_calls=True, reasoning={"effort": "low", "summary": "auto"},
        include=["reasoning.encrypted_content"], prompt_cache_key="crab-siwc-probe")


def probe_plan(model):
    plan = [(n, probe_body(model, n, v)) for n, v in REFUSED_FIELDS]
    plan.append(("system role", probe_body(model, "system role", None)))
    plan.append(("developer role", probe_body(model, "developer role", None)))
    plan += [(n, probe_body(model, n, v)) for n, v in CLIENT_FIELDS]
    plan.append(("agent shape (all client fields)", agent_shape_body(model)))
    return plan


# ---- HTTP --------------------------------------------------------------------------------------

def do_http(method, url, headers=None, data=None, timeout=HTTP_TIMEOUT_S):
    """One request, no retries, no redirects for POST. Returns a dict, never raises on HTTP errors."""
    req = urllib.request.Request(url, data=data, method=method, headers=headers or {})
    t0 = time.monotonic()
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            status, hdrs, raw = resp.status, dict(resp.headers.items()), resp.read()
    except urllib.error.HTTPError as e:
        status, hdrs, raw = e.code, dict(e.headers.items()), e.read()
    except (urllib.error.URLError, socket.timeout, TimeoutError, ConnectionError) as e:
        return {"status": None, "headers": {}, "raw": b"", "transport_error": type(e).__name__,
                "ms": int((time.monotonic() - t0) * 1000)}
    return {"status": status, "headers": hdrs, "raw": raw, "ms": int((time.monotonic() - t0) * 1000)}


def keep_headers(hdrs):
    out = {}
    for k, v in hdrs.items():
        lk = k.lower()
        if "cookie" in lk:
            continue
        if lk in ("content-type", "retry-after", "www-authenticate") or lk.startswith(("x-", "openai-")):
            out[lk] = v
    return out


def parse_sse(text):
    events, ev, data = [], None, []
    for line in text.splitlines() + [""]:
        if line.startswith("event:"):
            ev = line[6:].strip()
        elif line.startswith("data:"):
            data.append(line[5:].strip())
        elif line == "":
            if data:
                joined = "\n".join(data)
                try:
                    payload = json.loads(joined)
                except ValueError:
                    payload = {"_unparsed": joined[:200]}
                events.append((ev or (payload.get("type") if isinstance(payload, dict) else None), payload))
            ev, data = None, []
    return events


def squash(names):
    out, last, n = [], None, 0
    for x in names + [None]:
        if x == last:
            n += 1
            continue
        if last is not None:
            out.append(last if n == 1 else f"{last} x{n}")
        last, n = x, 1
    return out


def summarize(res):
    """A recordable summary of a response, plus the raw output items for follow-ups."""
    summary = {"status": res["status"], "ms": res.get("ms"), "headers": keep_headers(res["headers"])}
    if res.get("transport_error"):
        summary["transport_error"] = res["transport_error"]
        return summary, []
    text = res["raw"].decode("utf-8", "replace")
    ctype = res["headers"].get("Content-Type", res["headers"].get("content-type", ""))
    items = []
    if "event-stream" in ctype or text.lstrip().startswith(("event:", "data:")):
        events = parse_sse(text)
        summary["events"] = squash([e[0] for e in events])
        terminal = None
        for name, payload in events:
            if name == "response.output_item.done" and isinstance(payload, dict):
                items.append(payload.get("item"))
            if name in ("response.completed", "response.failed", "response.incomplete"):
                terminal = (name, payload)
            if name == "error":
                summary["error_event"] = payload
        summary["terminal"] = terminal[0] if terminal else None
        if terminal and isinstance(terminal[1], dict):
            r = terminal[1].get("response") or {}
            summary["response"] = {k: r.get(k) for k in
                                   ("status", "model", "usage", "incomplete_details", "error", "service_tier")
                                   if k in r}
            summary["response_keys"] = sorted(r.keys())
        summary["output_items"] = items
    else:
        try:
            body = json.loads(text)
        except ValueError:
            body = None
        if body is None:
            summary["body_text"] = text[:2000]
        else:
            summary["body"] = body
            if isinstance(body, dict) and isinstance(body.get("output"), list):
                items = body["output"]
    return summary, items


def error_of(summary):
    """(code, param, message) of a failed response, or None."""
    err = None
    body = summary.get("body")
    if isinstance(body, dict):
        err = body.get("error") if isinstance(body.get("error"), dict) else None
        if err is None and "detail" in body:
            err = {"message": body["detail"]}
    if err is None and isinstance(summary.get("response"), dict):
        err = summary["response"].get("error")
    if err is None and isinstance(summary.get("error_event"), dict):
        e = summary["error_event"]
        err = e.get("error") if isinstance(e.get("error"), dict) else e
    if err is None and summary.get("body_text"):
        err = {"message": summary["body_text"][:200]}
    if not isinstance(err, dict):
        return None
    return err.get("code"), err.get("param"), str(err.get("message") or "")[:200]


def classify(summary):
    st = summary.get("status")
    if st is None:
        return "transport error"
    if st == 200:
        if summary.get("terminal") in (None, "response.completed") and not error_of(summary):
            return "accepted" if summary.get("terminal") or "body" in summary else "200, no terminal event"
        return "200 then " + str(summary.get("terminal") or "error")
    return f"refused (HTTP {st})"


# ---- recorder ----------------------------------------------------------------------------------

class Recorder:
    def __init__(self):
        self.steps = []
        self.sanitizer = Sanitizer()

    def add(self, name, request=None, response=None, note=None, **extra):
        step = {"step": name}
        if request is not None:
            step["request"] = request
        if response is not None:
            step["response"] = response
        if note:
            step["note"] = note
        step.update(extra)
        self.steps.append(step)
        return step

    def write(self, meta):
        doc = self.sanitizer.clean({"meta": meta, "steps": self.steps})
        text = json.dumps(doc, indent=2, sort_keys=False, ensure_ascii=False)
        problems = self.sanitizer.leaks(text)
        if problems:
            raise SystemExit("refusing to write output, it still looks unsafe: " + "; ".join(problems))
        os.makedirs(OUT_DIR, exist_ok=True)
        path = os.path.join(OUT_DIR, "probe-" + datetime.now(timezone.utc).strftime("%Y%m%dT%H%M%SZ") + ".json")
        with open(path, "w", encoding="utf-8") as f:
            f.write(text + "\n")
        return path


def req_record(method, url, headers=None, body=None):
    h = {k: ("Bearer <token>" if k.lower() == "authorization" else v) for k, v in (headers or {}).items()}
    return {"method": method, "url": url, "headers": h, **({"body": body} if body is not None else {})}


# ---- loopback callback -------------------------------------------------------------------------

class CallbackListener:
    """Accepts exactly one callback with the expected state. Wrong path or state: rejected, keeps waiting."""

    def __init__(self, port, expected_state):
        self.expected = expected_state
        self.result = None
        self.rejected = []
        outer = self

        class Handler(http.server.BaseHTTPRequestHandler):
            def log_message(self, *a):
                pass

            def reply(self, code, text):
                body = text.encode()
                self.send_response(code)
                self.send_header("Content-Type", "text/plain; charset=utf-8")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

            def do_GET(self):
                parsed = urllib.parse.urlsplit(self.path)
                if parsed.path != CALLBACK_PATH:
                    outer.rejected.append("path")
                    return self.reply(404, "not found")
                q = {k: v[0] for k, v in urllib.parse.parse_qs(parsed.query).items()}
                if not secrets.compare_digest(q.get("state", ""), outer.expected):
                    outer.rejected.append("state")
                    return self.reply(400, "state mismatch")
                if outer.result is not None:
                    outer.rejected.append("second")
                    return self.reply(409, "already used")
                outer.result = q
                self.reply(200, "Signed in. You can close this tab and go back to the terminal.")

        self.server = http.server.HTTPServer(("127.0.0.1", port), Handler)
        self.server.timeout = 0.5
        self.port = self.server.server_address[1]
        self.redirect_uri = f"http://127.0.0.1:{self.port}{CALLBACK_PATH}"

    def wait(self, timeout_s):
        deadline = time.monotonic() + timeout_s
        while self.result is None and time.monotonic() < deadline:
            self.server.handle_request()
        self.server.server_close()
        return self.result


# ---- steps -------------------------------------------------------------------------------------

def step_discovery(rec):
    res = do_http("GET", DISCOVERY_URL, {"User-Agent": USER_AGENT, "Accept": "application/json"})
    summary, _ = summarize(res)
    doc = summary.get("body") if isinstance(summary.get("body"), dict) else {}
    picked = {k: doc.get(k) for k in (
        "issuer", "authorization_endpoint", "token_endpoint", "revocation_endpoint", "jwks_uri",
        "device_authorization_endpoint", "registration_endpoint", "scopes_supported",
        "grant_types_supported", "response_types_supported", "code_challenge_methods_supported",
        "token_endpoint_auth_methods_supported") if k in doc}
    rec.add("discovery", req_record("GET", DISCOVERY_URL), {"status": summary["status"], "ms": summary.get("ms")},
            fields=picked, endpoints_match_docs={
                "authorization_endpoint": doc.get("authorization_endpoint") == AUTHORIZE_URL,
                "token_endpoint": doc.get("token_endpoint") == TOKEN_URL},
            device_flow_advertised=("device_authorization_endpoint" in doc) or
            ("urn:ietf:params:oauth:grant-type:device_code" in (doc.get("grant_types_supported") or [])))
    return doc


def step_sign_in(rec, args, state_dir):
    host_id = "urn:uuid:" + str(uuid.uuid4())
    verifier, challenge = new_pkce()
    state, nonce = b64url(secrets.token_bytes(24)), b64url(secrets.token_bytes(24))
    for s in (verifier, state, nonce, host_id):
        rec.sanitizer.add(s)
    listener = CallbackListener(args.port, state)
    params = authorize_params(REGISTRATION_CLIENT_ID, listener.redirect_uri, state, nonce, challenge, host_id, True)
    url = authorize_url(params)
    print("\nOpen this URL in a browser on this machine and sign in with the ChatGPT account to use:\n")
    print(url + "\n")
    print(f"Waiting up to {CALLBACK_TIMEOUT_S // 60} minutes for the callback on {listener.redirect_uri} ...")
    if not args.no_browser:
        try:
            webbrowser.open(url)
        except Exception:
            pass
    t0 = time.monotonic()
    cb = listener.wait(CALLBACK_TIMEOUT_S)
    sign_in = {"redirect_uri_shape": f"http://127.0.0.1:<port>{CALLBACK_PATH}", "ms_to_callback": int((time.monotonic() - t0) * 1000),
               "rejected_callbacks": listener.rejected,
               "authorize_params": {k: ("<value>" if k in ("state", "nonce", "code_challenge", "ext_agent_host_id", "redirect_uri") else v)
                                    for k, v in params}}
    if cb is None:
        rec.add("sign-in", note="timed out waiting for the callback", **{"result": sign_in})
        return None
    sign_in["callback_params"] = sorted(cb.keys())
    sign_in["callback_scope"] = cb.get("scope")
    if "error" in cb:
        sign_in["oauth_error"] = {k: cb.get(k) for k in ("error", "error_description", "error_uri")}
        rec.add("sign-in", note="authorization ended with an OAuth error", **{"result": sign_in})
        return None
    code, issued = cb.get("code"), cb.get("client_id")
    rec.sanitizer.add(code)
    rec.sanitizer.add(issued)
    sign_in["issued_client_id_present"] = bool(issued)
    sign_in["issued_client_id_prefix_oaiapp"] = bool(issued and issued.startswith("oaiapp_"))
    rec.add("sign-in", note="client_id was issued in the callback; there is no separate registration call", **{"result": sign_in})
    if not code or not issued:
        return None

    form = token_request_form(issued, code, verifier, listener.redirect_uri)
    res = do_http("POST", TOKEN_URL, {"Content-Type": "application/x-www-form-urlencoded", "Accept": "application/json",
                                   "User-Agent": USER_AGENT}, urllib.parse.urlencode(form).encode())
    summary, _ = summarize(res)
    body = summary.get("body") if isinstance(summary.get("body"), dict) else {}
    tokens = {k: body.get(k) for k in ("access_token", "refresh_token", "id_token") if body.get(k)}
    for v in tokens.values():
        rec.sanitizer.add(v)
    rec.add("token exchange", req_record("POST", TOKEN_URL, body={"grant_type": "authorization_code", "client_id": "<issued>",
            "code": "<code>", "code_verifier": "<verifier>", "redirect_uri": "<uri>", "resource": API_BASE}),
            {"status": summary["status"], "ms": summary.get("ms"), "response_keys": sorted(body.keys()),
             "token_type": body.get("token_type"), "expires_in": body.get("expires_in"), "scope": body.get("scope"),
             "earliest_refresh_at": body.get("earliest_refresh_at"), "headers": summary["headers"],
             **({"error_body": summary.get("body") or summary.get("body_text")} if summary["status"] != 200 else {})},
            checks=token_checks(body, issued, nonce))
    if summary["status"] != 200 or "access_token" not in tokens:
        return None
    return {"client_id": issued, "host_id": host_id, "token_endpoint_body": body, **tokens}


def token_checks(body, issued, nonce):
    out = {"scope_has_direct": REQUIRED_SCOPE in str(body.get("scope", "")).split(),
           "has_refresh_token": bool(body.get("refresh_token"))}
    idc = jwt_claims(body.get("id_token", ""))
    if idc is not None:
        out["id_token_claim_names"] = sorted(idc.keys())
        out["id_token_iss_ok"] = idc.get("iss") == ISSUER
        out["id_token_aud_is_client"] = idc.get("aud") == issued or issued in (idc.get("aud") or [])
        out["id_token_nonce_ok"] = idc.get("nonce") == nonce
        out["id_token_signature_checked"] = False
    ac = jwt_claims(body.get("access_token", ""))
    if ac is not None:
        out["access_token_claim_names"] = sorted(ac.keys())
        out["access_token_aud"] = ac.get("aud")
        out["access_token_iss"] = ac.get("iss")
        out["access_token_scope"] = ac.get("scope")
        if isinstance(ac.get("exp"), int) and isinstance(ac.get("iat"), int):
            out["access_token_lifetime_s"] = ac["exp"] - ac["iat"]
    else:
        out["access_token_is_jwt"] = False
    return out


def step_models(rec, token, want):
    res = do_http("GET", MODELS_URL, models_headers(token))
    summary, _ = summarize(res)
    body = summary.get("body") if isinstance(summary.get("body"), dict) else {}
    models = body.get("models") if isinstance(body.get("models"), list) else []
    listed = [m for m in models if isinstance(m, dict) and m.get("visibility") == "list"]
    rec.add("models list", req_record("GET", MODELS_URL, models_headers(token)),
            {"status": summary["status"], "ms": summary.get("ms"), "top_level_keys": sorted(body.keys()),
             "model_entry_keys": sorted(models[0].keys()) if models and isinstance(models[0], dict) else [],
             "total": len(models), "listed": [{"slug": m.get("slug"), "display_name": m.get("display_name")} for m in listed],
             **({"error_body": summary.get("body") or summary.get("body_text")} if summary["status"] != 200 else {})})
    if want:
        return want
    # Cheapest first: a probe must not spend the plan's usage on a frontier model.
    for m in listed:
        if "luna" in (m.get("slug") or ""):
            return m.get("slug")
    return listed[0].get("slug") if listed else None


def post_responses(rec, name, token, body, note=None):
    headers = api_headers(token)
    res = do_http("POST", RESPONSES_URL, headers, json.dumps(body).encode())
    summary, items = summarize(res)
    err = error_of(summary)
    summary["classification"] = classify(summary)
    if err:
        summary["error"] = {"code": err[0], "param": err[1], "message": err[2]}
    rec.add(name, req_record("POST", RESPONSES_URL, headers, body), summary, note=note)
    return summary, items


def step_function_call(rec, token, model):
    body = base_body(model, [user_message(TOOL_PROMPT)], tools=[TIME_TOOL])
    summary, items = post_responses(rec, "responses: streamed, one function tool", token, body)
    calls = [i for i in items if isinstance(i, dict) and i.get("type") == "function_call"]
    return body, items, calls


def step_follow_up(rec, token, model, first_body, items, calls):
    if not calls:
        rec.add("responses: follow-up with function_call_output", note="skipped: the first answer had no function_call")
        return
    kept = []
    for it in items:
        if not isinstance(it, dict):
            continue
        if it.get("type") == "function_call":
            kept.append({k: it[k] for k in ("type", "call_id", "name", "arguments") if k in it})
        elif it.get("type") == "reasoning" and it.get("encrypted_content"):
            kept.append({k: v for k, v in it.items() if k != "id"})
    out = [{"type": "function_call_output", "call_id": c["call_id"], "output": "2026-01-01T00:00:00Z"} for c in calls]
    body = base_body(model, first_body["input"] + kept + out, tools=[TIME_TOOL])
    post_responses(rec, "responses: follow-up with function_call_output", token, body,
                   note="function_call items sent without their id; reasoning items without id, only when encrypted_content was present")


def step_refresh(rec, tokens, wait_s):
    old_access, old_refresh = tokens["access_token"], tokens["refresh_token"]
    form = refresh_form(tokens["client_id"], old_refresh)
    hdrs = {"Content-Type": "application/x-www-form-urlencoded", "Accept": "application/json", "User-Agent": USER_AGENT}
    req = req_record("POST", TOKEN_URL, body={"grant_type": "refresh_token", "client_id": "<issued>", "refresh_token": "<refresh>", "resource": API_BASE})
    res = do_http("POST", TOKEN_URL, hdrs, urllib.parse.urlencode(form).encode())
    summary, _ = summarize(res)
    body = summary.get("body") if isinstance(summary.get("body"), dict) else {}
    earliest = parse_time(tokens.get("token_endpoint_body", {}).get("earliest_refresh_at"))
    if summary["status"] != 200 and wait_s and earliest is not None:
        delta = earliest - time.time()
        if 0 < delta <= wait_s:
            rec.add("refresh (first try)", req, {"status": summary["status"], "error_body": summary.get("body") or summary.get("body_text")},
                    note=f"refused before earliest_refresh_at, waiting {int(delta)} s")
            time.sleep(delta + 2)
            res = do_http("POST", TOKEN_URL, hdrs, urllib.parse.urlencode(form).encode())
            summary, _ = summarize(res)
            body = summary.get("body") if isinstance(summary.get("body"), dict) else {}
    new = {k: body.get(k) for k in ("access_token", "refresh_token", "id_token") if body.get(k)}
    for v in new.values():
        rec.sanitizer.add(v)
    rec.add("refresh", req,
            {"status": summary["status"], "ms": summary.get("ms"), "response_keys": sorted(body.keys()),
             "expires_in": body.get("expires_in"), "scope": body.get("scope"), "earliest_refresh_at": body.get("earliest_refresh_at"),
             "refresh_token_rotated": bool(new.get("refresh_token")) and new.get("refresh_token") != old_refresh,
             "access_token_changed": bool(new.get("access_token")) and new.get("access_token") != old_access,
             "id_token_returned": "id_token" in new, "headers": summary["headers"],
             **({"error_body": summary.get("body") or summary.get("body_text")} if summary["status"] != 200 else {})})
    if summary["status"] != 200 or "access_token" not in new:
        return None
    merged = dict(tokens)
    merged.update(new)
    merged["token_endpoint_body"] = body
    return merged


def step_old_access_token(rec, old_token):
    res = do_http("GET", MODELS_URL, {"Authorization": "Bearer " + old_token, "User-Agent": USER_AGENT, "originator": AGENT_NAME})
    summary, _ = summarize(res)
    rec.add("old access token after refresh (GET /v1/models)", req_record("GET", MODELS_URL, {"Authorization": "x"}),
            {"status": summary["status"], **({"error_body": summary.get("body") or summary.get("body_text")} if summary["status"] != 200 else {})})


def step_field_matrix(rec, token, model):
    rows = []
    for name, body in probe_plan(model):
        summary, _ = post_responses(rec, "probe: " + name, token, body)
        err = summary.get("error") or {}
        rows.append((name, summary["classification"], err.get("code"), err.get("param")))
        time.sleep(0.5)
    return rows


def step_bad_token(rec, model):
    body = base_body(model, [user_message(TINY_PROMPT)])
    post_responses(rec, "probe: invalid access token", "invalid-token-probe", body,
                   note="a made-up access token, to record the 401 body")


def step_revoke(rec, discovery, tokens):
    endpoint = discovery.get("revocation_endpoint")
    if not endpoint:
        rec.add("revoke", note="no revocation_endpoint in the discovery document; disconnect the app in ChatGPT Settings")
        return
    form = [("token", tokens["refresh_token"]), ("token_type_hint", "refresh_token"), ("client_id", tokens["client_id"])]
    res = do_http("POST", endpoint, {"Content-Type": "application/x-www-form-urlencoded", "User-Agent": USER_AGENT}, urllib.parse.urlencode(form).encode())
    summary, _ = summarize(res)
    rec.add("revoke refresh token", req_record("POST", endpoint, body={"token": "<refresh>", "token_type_hint": "refresh_token", "client_id": "<issued>"}),
            {"status": summary["status"], "empty_body": not res["raw"]})


# ---- saved tokens ------------------------------------------------------------------------------

def inside_git_tree(path):
    p = os.path.abspath(path)
    while True:
        if os.path.exists(os.path.join(p, ".git")):
            return True
        parent = os.path.dirname(p)
        if parent == p:
            return False
        p = parent


def save_tokens(dirpath, tokens):
    os.makedirs(dirpath, mode=0o700, exist_ok=True)
    path = os.path.join(dirpath, "siwc-spike-tokens.json")
    keys = ("client_id", "host_id", "access_token", "refresh_token", "id_token", "token_endpoint_body")
    fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    with os.fdopen(fd, "w") as f:
        json.dump({k: tokens.get(k) for k in keys}, f)
    os.chmod(path, 0o600)
    return path


def load_tokens(path):
    st = os.stat(path)
    if st.st_mode & (stat.S_IRWXG | stat.S_IRWXO):
        raise SystemExit(f"{path}: mode must be 0600 (group/other have access)")
    with open(path) as f:
        return json.load(f)


# ---- dry run and self-test ---------------------------------------------------------------------

def dry_run(model):
    model = model or "<model-slug from GET /v1/models>"
    params = authorize_params(REGISTRATION_CLIENT_ID, f"http://127.0.0.1:<port>{CALLBACK_PATH}", "<state>", "<nonce>",
                              "<code_challenge>", "urn:uuid:<host-id>", True)
    plan = [
        {"step": "discovery", **req_record("GET", DISCOVERY_URL)},
        {"step": "authorize (browser, loopback callback, one callback accepted, 5 min)", "method": "GET", "url": authorize_url(params)},
        {"step": "token exchange", **req_record("POST", TOKEN_URL, {"Content-Type": "application/x-www-form-urlencoded"},
                                                 dict(token_request_form("<issued client_id>", "<code>", "<verifier>", "http://127.0.0.1:<port>" + CALLBACK_PATH)))},
        {"step": "models", **req_record("GET", MODELS_URL, models_headers("x"))},
        {"step": "responses: streamed, one function tool", **req_record("POST", RESPONSES_URL, api_headers("x"), base_body(model, [user_message(TOOL_PROMPT)], tools=[TIME_TOOL]))},
        {"step": "responses: follow-up", **req_record("POST", RESPONSES_URL, api_headers("x"), base_body(model, [user_message(TOOL_PROMPT), {"type": "function_call", "call_id": "<call_id>", "name": "get_time", "arguments": "{\"timezone\":\"UTC\"}"}, {"type": "function_call_output", "call_id": "<call_id>", "output": "2026-01-01T00:00:00Z"}], tools=[TIME_TOOL]))},
        {"step": "refresh", **req_record("POST", TOKEN_URL, {"Content-Type": "application/x-www-form-urlencoded"}, dict(refresh_form("<issued client_id>", "<refresh_token>")))},
        {"step": "old access token after refresh", **req_record("GET", MODELS_URL, {"Authorization": "x"})},
    ]
    for name, body in probe_plan(model):
        plan.append({"step": "probe: " + name, **req_record("POST", RESPONSES_URL, api_headers("x"), body)})
    plan.append({"step": "probe: invalid access token", **req_record("POST", RESPONSES_URL, api_headers("invalid"), base_body(model, [user_message(TINY_PROMPT)]))})
    plan.append({"step": "revoke (only with --revoke)", **req_record("POST", "<revocation_endpoint from discovery>", None, {"token": "<refresh_token>", "token_type_hint": "refresh_token", "client_id": "<issued client_id>"})})
    print(json.dumps(plan, indent=2))
    print(f"\n{len(plan)} planned requests, none sent (dry run). Responses calls: {2 + len(probe_plan(model)) + 1}.", file=sys.stderr)


def self_test():
    fails = []

    def check(name, cond):
        print(("ok   " if cond else "FAIL ") + name)
        if not cond:
            fails.append(name)

    # fixtures are assembled from pieces so no literal token-like string sits in this file
    jwt = "ey" + "J" + "hbGciOiJub25lIn0." + "ey" + "J" + "mYWtlIjoxfQ." + "ZmFrZXNpZw"
    fake_key = "s" + "k-" + "FAKEFAKEFAKEFAKE0000"
    fake_acct = "acc" + "t_" + "FAKE0000"
    fake_user = "use" + "r-" + "FAKE000000"
    fake_mail = "someone" + "\x40" + "example.invalid"
    fake_client = "oaia" + "pp_" + "FAKE0000"
    fake_host = "urn:uuid:" + "00000000-0000-4000-8000-000000000000"
    opaque = "A" * 60

    s = Sanitizer()
    s.add("custom-secret-value")
    doc = {
        "access_token": jwt, "note": f"token {jwt} used by {fake_mail}", "k": fake_key, "a": fake_acct, "u": fake_user,
        "c": fake_client, "h": fake_host, "x": opaque, "s": "custom-secret-value inside text",
        "hdr": "Authorization: Bearer abc.def.ghi", "ok": "plain text stays", "scope": "openid profile",
        "nested": [{"refresh_token": "r", "model": "gpt-model-x"}], "n": 5,
    }
    out = s.clean(doc)
    text = json.dumps(out)
    check("jwt removed", jwt not in text and "<jwt>" in text)
    check("email removed", fake_mail not in text)
    check("api key removed", fake_key not in text)
    check("account id removed", fake_acct not in text)
    check("user id removed", fake_user not in text)
    check("client id removed", fake_client not in text)
    check("host id removed", fake_host not in text)
    check("opaque string removed", opaque not in text)
    check("registered secret removed", "custom-secret-value" not in text)
    check("bearer header removed", "abc.def.ghi" not in text)
    check("secret keys redacted", out["access_token"] == "<redacted>" and out["nested"][0]["refresh_token"] == "<redacted>")
    check("plain values kept", out["ok"] == "plain text stays" and out["scope"] == "openid profile" and out["nested"][0]["model"] == "gpt-model-x" and out["n"] == 5)
    kept = Sanitizer().clean({"id": fake_acct, "model": "gpt-model-x", "code": "invalid_api_key"})
    check("service URLs survive the opaque rule", Sanitizer().clean({"u": "https://auth.openai.com/api/accounts/oauth/token"})["u"] == "https://auth.openai.com/api/accounts/oauth/token")
    check("kept keys still get the id patterns", kept["id"] == "<account-id>")
    check("error codes are not redacted", kept["code"] == "invalid_api_key")
    check("parse_time", parse_time(5) == 5.0 and parse_time("1970-01-01T00:00:10Z") == 10.0 and parse_time("x") is None)
    check("leak detector fires on a leak", bool(s.leaks("x " + jwt)))
    check("leak detector quiet on clean output", not s.leaks(text))

    # PKCE: RFC 7636 appendix B
    check("pkce S256 test vector", pkce_challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk") == "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM")
    v, c = new_pkce()
    check("pkce verifier length and charset", 43 <= len(v) <= 128 and re.fullmatch(r"[A-Za-z0-9_-]+", v) is not None and c == pkce_challenge(v))

    # authorize URL
    u = authorize_url(authorize_params(REGISTRATION_CLIENT_ID, "http://127.0.0.1:1/auth/callback", "st", "no", "ch", "urn:uuid:x", True))
    q = urllib.parse.parse_qs(urllib.parse.urlsplit(u).query)
    check("authorize url has registration client and name hint", q["client_id"] == [REGISTRATION_CLIENT_ID] and q["agent_name_hint"] == [AGENT_NAME])
    check("authorize url scope and resource", q["scope"] == [SCOPE] and q["resource"] == [API_BASE] and q["code_challenge_method"] == ["S256"])
    u2 = authorize_url(authorize_params("oaiapp_x", "http://127.0.0.1:1/auth/callback", "st", "no", "ch", "urn:uuid:x", False))
    check("reauthorization omits agent_name_hint", "agent_name_hint" not in u2)

    # loopback callback: wrong path and wrong state rejected, first good one accepted, a second one refused
    lis = CallbackListener(0, "good-state")
    holder = {}
    t = threading.Thread(target=lambda: holder.update(r=lis.wait(10)))
    t.start()

    def get(path):
        try:
            with urllib.request.urlopen("http://127.0.0.1:%d%s" % (lis.port, path), timeout=5) as r:
                return r.status
        except urllib.error.HTTPError as e:
            return e.code
        except Exception:
            return None

    st_path = get("/other?state=good-state")
    st_bad = get(CALLBACK_PATH + "?state=evil&code=x")
    st_ok = get(CALLBACK_PATH + "?state=good-state&code=abc&client_id=cid")
    t.join(12)
    st_after = get(CALLBACK_PATH + "?state=good-state&code=again")
    check("callback: wrong path 404", st_path == 404)
    check("callback: wrong state 400", st_bad == 400)
    check("callback: matching state accepted once", st_ok == 200 and holder.get("r", {}).get("code") == "abc")
    check("callback: listener closed afterwards", st_after is None)
    check("callback: rejects were recorded", lis.rejected == ["path", "state"])

    # plan and probe bodies
    body_names = [n for n, _ in probe_plan("m")]
    check("probe matrix covers the documented refused fields", all(n in body_names for n, _ in REFUSED_FIELDS) and "system role" in body_names)
    check("probe bodies are store=false, stream=true unless probing them", all(b["store"] is False and b["stream"] is True for n, b in probe_plan("m") if n not in ("store=true", "stream=false")))
    check("jwt_claims decodes the fixture", jwt_claims(jwt) == {"fake": 1})
    check("classify handles a refusal", classify({"status": 400, "body": {"error": {"code": "x"}}}) == "refused (HTTP 400)")
    check("sse parser", parse_sse("event: a\ndata: {\"type\":\"a\"}\n\ndata: {\"type\":\"b\"}\n\n")[1][0] == "b")
    check("squash", squash(["a", "b", "b", "b", "c"]) == ["a", "b x3", "c"])
    print("\n%s" % ("self-test passed" if not fails else "self-test FAILED: " + ", ".join(fails)))
    return 0 if not fails else 1


# ---- main --------------------------------------------------------------------------------------

def parse_args(argv):
    ap = argparse.ArgumentParser(description="Live probe for Sign in with ChatGPT (open-source token sharing), as agent crab.")
    ap.add_argument("--model", help="model slug (default: a luna model from GET /v1/models, else the first one listed)")
    ap.add_argument("--dry-run", action="store_true", help="print the planned requests with placeholders; no network")
    ap.add_argument("--self-test", action="store_true", help="test the sanitizer, PKCE and the callback listener; no network")
    ap.add_argument("--port", type=int, default=0, help="loopback port (default: ephemeral). The docs example uses 1455.")
    ap.add_argument("--no-browser", action="store_true", help="only print the URL")
    ap.add_argument("--skip-probes", action="store_true", help="skip the request-field matrix")
    ap.add_argument("--save", metavar="DIR", help="write tokens (mode 0600) to DIR; must be outside any git checkout")
    ap.add_argument("--load", metavar="FILE", help="reuse tokens saved by --save, skip the sign-in")
    ap.add_argument("--revoke", action="store_true", help="revoke the refresh token at the end (not with --save)")
    ap.add_argument("--wait-refresh", type=int, default=0, metavar="SECONDS",
                    help="if the refresh is refused before earliest_refresh_at, wait up to this long and retry once")
    return ap.parse_args(argv)


def main(argv):
    args = parse_args(argv)
    if args.self_test:
        return self_test()
    if args.dry_run:
        dry_run(args.model)
        return 0
    if args.save and args.revoke:
        sys.exit("--save and --revoke contradict each other")
    if args.save and inside_git_tree(args.save):
        sys.exit("--save DIR is inside a git checkout; pick a scratch directory outside it")

    rec = Recorder()
    meta = {"started": now_iso(), "python": platform.python_version(), "os": platform.system(), "agent_name": AGENT_NAME, "tool": "spikes/siwc/probe.py"}
    path = None
    try:
        discovery = step_discovery(rec)
        if args.load:
            tokens = load_tokens(args.load)
            for k in ("access_token", "refresh_token", "id_token", "client_id", "host_id"):
                rec.sanitizer.add(tokens.get(k))
            rec.add("sign-in", note="skipped: tokens loaded from a file (--load)")
        else:
            tokens = step_sign_in(rec, args, args.save)
        if not tokens:
            print("\nsign-in did not complete; see the output file", file=sys.stderr)
            return 2
        if args.save:
            print("tokens saved to", save_tokens(args.save, tokens))

        model = step_models(rec, tokens["access_token"], args.model)
        if not model:
            print("\nno model: pass --model", file=sys.stderr)
            return 2
        meta["model"] = model
        print("model:", model)

        first_body, items, calls = step_function_call(rec, tokens["access_token"], model)
        step_follow_up(rec, tokens["access_token"], model, first_body, items, calls)

        if tokens.get("refresh_token"):
            old_access = tokens["access_token"]
            refreshed = step_refresh(rec, tokens, args.wait_refresh)
            if refreshed:
                step_old_access_token(rec, old_access)
                tokens = refreshed
                if args.save:
                    save_tokens(args.save, tokens)
        else:
            rec.add("refresh", note="skipped: no refresh_token was issued")

        rows = [] if args.skip_probes else step_field_matrix(rec, tokens["access_token"], model)
        step_bad_token(rec, model)
        if args.revoke and tokens.get("refresh_token"):
            step_revoke(rec, discovery, tokens)

        if rows:
            print("\nfield matrix:")
            for name, cls, code, param in rows:
                print(f"  {name:36} {cls:24} {code or ''} {param or ''}")
        return 0
    finally:
        meta["finished"] = now_iso()
        try:
            path = rec.write(meta)
            print("\nsanitized output:", os.path.relpath(path))
        except SystemExit as e:
            print(str(e), file=sys.stderr)
            raise


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
