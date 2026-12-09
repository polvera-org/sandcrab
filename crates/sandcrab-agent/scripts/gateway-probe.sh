#!/usr/bin/env bash
# Probe an OpenAI-compatible Chat Completions server with the requests sandcrab-agent sends, and
# record what comes back as sanitized fixtures. Costs a few cents on a cheap model.
#
#   OPENCODE_API_KEY=...   scripts/gateway-probe.sh opencode   <model> [out_dir]
#   OPENROUTER_API_KEY=... scripts/gateway-probe.sh openrouter <model> [out_dir]
#   PROBE_API_KEY=...      scripts/gateway-probe.sh <base_url> <model> [out_dir]
#
# The key is read from the environment only, handed to curl on stdin (not in argv), and
# never printed. Output is sanitized: response ids, fingerprints, provider routing names and
# signatures are replaced, and tool-call ids are renumbered (call_fixture_1, ...). Read the
# files before committing them all the same.
#
# Optional: PROBE_REASONING_MODEL=<id> (a model that reasons), PROBE_CACHE_CONTROL=1 (send
# `cache_control` parts in the caching check).
set -euo pipefail

target="${1:?usage: gateway-probe.sh opencode|openrouter|<base_url> <model> [out_dir]}"
model="${2:?model id}"
out="${3:-./gateway-probe-out}"

# fake_key: well-formed for the server but obviously not real (a key of the wrong shape can be
# answered as "no key at all", which is not the error a wrong key gets).
session=()
case "$target" in
  opencode)
    base="https://opencode.ai/inference/openai/v1"; key="${OPENCODE_API_KEY:-}"
    fake_key="oc_sk_000000000000_00000000000000000000000000000000"
    # OpenCode's own header; no other server is sent it.
    session=(-H "x-opencode-session: ses_probe$$") ;;
  openrouter)
    base="https://openrouter.ai/api/v1"; key="${OPENROUTER_API_KEY:-}"
    fake_key="sk-or-v1-0000000000000000000000000000000000000000000000000000000000000000" ;;
  http://*|https://*)
    base="${target%/}"; key="${PROBE_API_KEY:-}"
    fake_key="sk-00000000000000000000000000000000" ;;
  *) echo "unknown target: $target" >&2; exit 2 ;;
esac
[ -n "$key" ] || { echo "no key in the environment for $target" >&2; exit 2; }
command -v python3 >/dev/null || { echo "python3 is needed" >&2; exit 2; }
mkdir -p "$out"

# POST $1 (a JSON file) with key $2; body to $3; prints the HTTP status.
post() {
  printf 'header = "Authorization: Bearer %s"\n' "$2" |
    curl -sS -K - -o "$3" -w '%{http_code}' -m 180 \
      -H 'content-type: application/json' -H 'accept: text/event-stream' \
      ${session[@]+"${session[@]}"} \
      --data-binary "@$1" "$base/chat/completions"
}

# Replace what identifies an account or a generation.
sanitize() {
  python3 -I -c '
import json, re, sys
calls = {}
def clean(v, in_tool_call=False):
    if isinstance(v, list):
        return [clean(x, in_tool_call) for x in v]
    if not isinstance(v, dict):
        return v
    out = {}
    for k, x in v.items():
        if k == "id" and isinstance(x, str):
            # Tool-call ids stay distinct (the follow-up pairs results by them).
            out[k] = calls.setdefault(x, "call_fixture_%d" % (len(calls) + 1)) if in_tool_call else "<id>"
        elif k in ("system_fingerprint", "provider", "user_id", "request_id", "generation_id") and isinstance(x, str):
            out[k] = "<%s>" % k
        elif k == "created":
            out[k] = 0
        elif k == "signature" and isinstance(x, str):
            out[k] = "c2lnbmF0dXJlLWZpeHR1cmU="
        elif k == "data" and isinstance(x, str) and v.get("type", "").startswith("reasoning"):
            out[k] = "ZGF0YS1maXh0dXJl"
        else:
            out[k] = clean(x, in_tool_call or k == "tool_calls")
    return out
def line(l):
    body = l[5:].strip() if l.startswith("data:") else l.strip()
    try:
        v = json.loads(body)
    except ValueError:
        return re.sub(r"(sk|oc_sk|sk-or)[-_][A-Za-z0-9_\-]{8,}", "<key>", l)
    text = json.dumps(clean(v), separators=(",", ":"), ensure_ascii=False)
    return ("data: " if l.startswith("data:") else "") + text + "\n"
sys.stdout.write("".join(line(l) for l in sys.stdin))'
}

# Summarize a stream: delta keys seen, finish reason, usage, assembled tool calls.
summarize() {
  python3 -I -c '
import json, sys
keys, finish, usage, calls, text, reasoning, done = set(), None, None, {}, "", {}, False
for line in open(sys.argv[1], encoding="utf-8", errors="replace"):
    if not line.startswith("data:"):
        continue
    d = line[5:].strip()
    if d == "[DONE]":
        done = True
        continue
    try:
        c = json.loads(d)
    except ValueError:
        print("  unparsable chunk:", d[:120]); continue
    if "error" in c:
        print("  in-stream error:", json.dumps(c["error"])[:300])
    usage = c.get("usage") or usage
    for ch in c.get("choices") or []:
        delta = ch.get("delta") or {}
        keys |= set(delta)
        finish = ch.get("finish_reason") or finish
        text += delta.get("content") or ""
        for f in ("reasoning", "reasoning_content"):
            if isinstance(delta.get(f), str) and delta[f]:
                reasoning[f] = reasoning.get(f, 0) + len(delta[f])
        for t in delta.get("tool_calls") or []:
            slot = calls.setdefault(t.get("index", 0), {"id": None, "name": None, "arguments": "", "pieces": 0})
            fn = t.get("function") or {}
            slot["id"] = t.get("id") or slot["id"]
            slot["name"] = fn.get("name") or slot["name"]
            if isinstance(fn.get("arguments"), str):
                slot["arguments"] += fn["arguments"]; slot["pieces"] += 1
print("  delta keys:", sorted(keys))
print("  finish_reason:", finish, " [DONE]:", done)
print("  usage:", json.dumps(usage))
print("  reasoning chars by field:", reasoning or "none")
print("  text:", repr(text[:120]))
for i in sorted(calls):
    c = calls[i]
    try:
        json.loads(c["arguments"] or "{}"); ok = "valid JSON"
    except ValueError:
        ok = "NOT valid JSON"
    print("  tool_call[%s]: id=%s name=%s pieces=%s arguments=%s (%s)" % (i, c["id"], c["name"], c["pieces"], c["arguments"][:120], ok))
json.dump({str(i): calls[i] for i in calls}, open(sys.argv[1] + ".calls", "w"))
' "$1"
}

tools='[
 {"type":"function","function":{"name":"bash","description":"Run a shell command","parameters":{"type":"object","properties":{"command":{"type":"string"}},"required":["command"]}}},
 {"type":"function","function":{"name":"file_read","description":"Read a file","parameters":{"type":"object","properties":{"path":{"type":"string"}},"required":["path"]}}}
]'

run() { # name, request file
  local name="$1" req="$2" raw status
  raw="$(mktemp)"
  status="$(post "$req" "$key" "$raw")"
  sanitize <"$raw" >"$out/$name"
  rm -f "$raw"
  echo "== $name: HTTP $status"
  if [ "$status" = 200 ]; then summarize "$out/$name"; else head -c 600 "$out/$name"; echo; fi
}

req="$(mktemp)"
trap 'rm -f "$req" "$out"/*.calls' EXIT

echo "# $base  model $model"

# 1. A streamed tool call, then the follow-up with the tool result.
cat >"$req" <<EOF
{"model":"$model","stream":true,"stream_options":{"include_usage":true},"tools":$tools,
 "messages":[{"role":"system","content":"You are a coding agent. Use the tools."},
             {"role":"user","content":"Run \`ls /work\` with the bash tool."}]}
EOF
run tool_call.sse "$req"
if [ -s "$out/tool_call.sse.calls" ]; then
  python3 -I -c '
import json, sys
calls = json.load(open(sys.argv[1]))
if not calls: sys.exit(1)
tc = [{"id": c["id"], "type": "function", "function": {"name": c["name"], "arguments": c["arguments"] or "{}"}} for _, c in sorted(calls.items())]
msgs = [{"role": "system", "content": "You are a coding agent. Use the tools."},
        {"role": "user", "content": "Run `ls /work` with the bash tool."},
        {"role": "assistant", "content": None, "tool_calls": tc}]
msgs += [{"role": "tool", "tool_call_id": c["id"], "content": "a.png\nb.txt"} for c in tc]
json.dump({"model": sys.argv[2], "stream": True, "stream_options": {"include_usage": True},
           "tools": json.loads(sys.argv[3]), "messages": msgs}, open(sys.argv[4], "w"))
' "$out/tool_call.sse.calls" "$model" "$tools" "$req" && run tool_result_followup.sse "$req"
fi

# 2. Parallel tool calls.
cat >"$req" <<EOF
{"model":"$model","stream":true,"stream_options":{"include_usage":true},"tools":$tools,
 "messages":[{"role":"user","content":"In one step, call both tools at once: bash with \`ls /work\` and file_read with /work/README.md."}]}
EOF
run parallel_tool_calls.sse "$req"

# 3. Prompt caching: the same long prefix twice; compare the cached-token fields in usage.
python3 -I -c '
import json, sys
prefix = "Reference notes, keep for later. " + ("The quick brown fox jumps over the lazy dog. " * 700)
sysmsg = prefix if sys.argv[3] != "1" else [{"type": "text", "text": prefix, "cache_control": {"type": "ephemeral"}}]
json.dump({"model": sys.argv[1], "stream": True, "stream_options": {"include_usage": True}, "max_tokens": 16,
           "messages": [{"role": "system", "content": sysmsg}, {"role": "user", "content": "Say ok."}]}, open(sys.argv[2], "w"))
' "$model" "$req" "${PROBE_CACHE_CONTROL:-0}"
run cache_first.sse "$req"
/bin/sleep 2
run cache_second.sse "$req"

# 4. Reasoning: which delta field carries it.
if [ -n "${PROBE_REASONING_MODEL:-}" ]; then
  cat >"$req" <<EOF
{"model":"$PROBE_REASONING_MODEL","stream":true,"stream_options":{"include_usage":true},"reasoning_effort":"low",
 "messages":[{"role":"user","content":"Which is larger, 9.11 or 9.9? Think, then answer in one word."}]}
EOF
  run reasoning.sse "$req"
fi

# 5. Error bodies: a well-formed but fake key, an unknown model.
cat >"$req" <<EOF
{"model":"$model","stream":true,"messages":[{"role":"user","content":"hi"}]}
EOF
raw="$(mktemp)"
status="$(post "$req" "$fake_key" "$raw")"
sanitize <"$raw" >"$out/error_bad_key.json"; rm -f "$raw"
echo "== error_bad_key.json: HTTP $status"; head -c 600 "$out/error_bad_key.json"; echo
cat >"$req" <<EOF
{"model":"no-such-model-crabagent-probe","stream":true,"messages":[{"role":"user","content":"hi"}]}
EOF
run error_unknown_model.json "$req"

echo "# sanitized output in $out (read it before committing any of it)"
