#!/usr/bin/env bash
# Probe a Responses API server with the requests sandcrab-agent sends, and record what comes back
# as sanitized fixtures. Costs a few cents on a cheap model. Nothing on this path has been
# verified live yet: this script is how to do it (docs/design/agent-providers.md lists what
# to look at).
#
#   OPENAI_API_KEY=...  scripts/responses-probe.sh openai <model> [out_dir]
#   PROBE_API_KEY=...   scripts/responses-probe.sh <base_url> <model> [out_dir]
#   PROBE_ACCESS_TOKEN=... PROBE_ACCOUNT_ID=... scripts/responses-probe.sh codex <model> [out_dir]
#
# `codex` sends a ChatGPT access token to the ChatGPT-backed endpoint. OpenAI's published
# terms do not allow another client to do that (docs/design/agent-providers.md, part C);
# only the account holder may decide to, and the script asks for PROBE_ALLOW_CODEX=1. It
# reads the token from the environment only and never opens a credential file.
#
# The key or token is read from the environment only, handed to curl on stdin (not in argv),
# and never printed. Output is sanitized: response, item and account ids are replaced,
# call ids renumbered (call_fixture_1, ...), encrypted reasoning content replaced. Read the
# files before committing them all the same.
#
# Optional: PROBE_EFFORT=<value> (default low), PROBE_NO_SUMMARY=1 (do not ask for reasoning
# summaries).
set -euo pipefail

target="${1:?usage: responses-probe.sh openai|codex|<base_url> <model> [out_dir]}"
model="${2:?model id}"
out="${3:-./responses-probe-out}"

extra=()
developer=0
case "$target" in
  openai)
    base="https://api.openai.com/v1"; key="${OPENAI_API_KEY:-}"
    fake_key="sk-proj-00000000000000000000000000000000" ;;
  codex)
    [ "${PROBE_ALLOW_CODEX:-}" = 1 ] || {
      echo "codex: not allowed by OpenAI's published terms (see docs/design/agent-providers.md);" >&2
      echo "set PROBE_ALLOW_CODEX=1 if this is your account and you accept the risk" >&2
      exit 2
    }
    base="https://chatgpt.com/backend-api/codex"; key="${PROBE_ACCESS_TOKEN:-}"
    fake_key="eyJhbGciOiJub25lIn0.eyJleHAiOjB9.probe"
    [ -n "${PROBE_ACCOUNT_ID:-}" ] || { echo "PROBE_ACCOUNT_ID is not set" >&2; exit 2; }
    extra=(-H "chatgpt-account-id: $PROBE_ACCOUNT_ID" -H "originator: sandcrab-agent"
           -H "session-id: probe-$$")
    developer=1 ;;
  http://*|https://*)
    base="${target%/}"; key="${PROBE_API_KEY:-}"
    fake_key="sk-00000000000000000000000000000000" ;;
  *) echo "unknown target: $target" >&2; exit 2 ;;
esac
[ -n "$key" ] || { echo "no key or token in the environment for $target" >&2; exit 2; }
command -v python3 >/dev/null || { echo "python3 is needed" >&2; exit 2; }
mkdir -p "$out"

# POST $1 (a JSON file) with key $2; body to $3; prints the HTTP status.
post() {
  printf 'header = "Authorization: Bearer %s"\n' "$2" |
    curl -sS -K - -o "$3" -w '%{http_code}' -m 180 \
      -H 'content-type: application/json' -H 'accept: text/event-stream' \
      ${extra[@]+"${extra[@]}"} \
      --data-binary "@$1" "$base/responses"
}

# Replace what identifies an account or a generation.
sanitize() {
  python3 -I -c '
import json, re, sys
calls = {}
SECRET = re.compile(r"(sk-[A-Za-z0-9_\-]{8,}|eyJ[A-Za-z0-9_\-]{8,}\.[A-Za-z0-9_\-]+\.[A-Za-z0-9_\-]*)")
def clean(v):
    if isinstance(v, list):
        return [clean(x) for x in v]
    if isinstance(v, str):
        return SECRET.sub("<secret>", v)
    if not isinstance(v, dict):
        return v
    out = {}
    for k, x in v.items():
        if k == "call_id" and isinstance(x, str):
            # Call ids stay distinct (the follow-up pairs outputs by them).
            out[k] = calls.setdefault(x, "call_fixture_%d" % (len(calls) + 1))
        elif k in ("id", "item_id", "response_id") and isinstance(x, str):
            out[k] = "<%s>" % x.split("_")[0] if "_" in x else "<id>"
        elif k == "encrypted_content" and isinstance(x, str):
            out[k] = "gAAAAAB-probe-encrypted"
        elif k in ("user", "safety_identifier", "prompt_cache_key", "organization", "account_id") and isinstance(x, str):
            out[k] = "<%s>" % k
        elif k in ("created_at", "completed_at"):
            out[k] = 0
        elif k == "instructions" and isinstance(x, str):
            out[k] = x[:80]
        else:
            out[k] = clean(x)
    return out
def line(l):
    body = l[5:].strip() if l.startswith("data:") else l.strip()
    try:
        v = json.loads(body)
    except ValueError:
        return SECRET.sub("<secret>", l)
    text = json.dumps(clean(v), separators=(",", ":"), ensure_ascii=False)
    return ("data: " if l.startswith("data:") else "") + text + "\n"
sys.stdout.write("".join(line(l) for l in sys.stdin))'
}

# Summarize a stream: event types, terminal event, usage, output items. Writes the finished
# output items next to the file for the follow-up request.
summarize() {
  python3 -I -c '
import json, sys
types, items, terminal, usage, text, summary = {}, [], None, None, "", 0
for line in open(sys.argv[1], encoding="utf-8", errors="replace"):
    if not line.startswith("data:"):
        continue
    d = line[5:].strip()
    try:
        e = json.loads(d)
    except ValueError:
        print("  unparsable event:", d[:120]); continue
    t = e.get("type", "?")
    types[t] = types.get(t, 0) + 1
    if t == "response.output_item.done":
        items.append(e.get("item") or {})
    elif t == "response.output_text.delta":
        text += e.get("delta") or ""
    elif t == "response.reasoning_summary_text.delta":
        summary += len(e.get("delta") or "")
    elif t in ("response.completed", "response.incomplete", "response.failed"):
        terminal = t
        r = e.get("response") or {}
        usage = r.get("usage")
        if r.get("incomplete_details"): print("  incomplete_details:", json.dumps(r["incomplete_details"]))
        if r.get("error"): print("  error:", json.dumps(r["error"])[:300])
    elif t == "error":
        terminal = t
        print("  in-stream error:", json.dumps(e)[:300])
print("  event types:", json.dumps(types, sort_keys=True))
print("  terminal event:", terminal)
print("  usage:", json.dumps(usage))
print("  reasoning summary chars:", summary)
print("  text:", repr(text[:120]))
for i in items:
    k = i.get("type")
    if k == "function_call":
        try:
            json.loads(i.get("arguments") or "{}"); ok = "valid JSON"
        except ValueError:
            ok = "NOT valid JSON"
        print("  function_call: call_id=%s name=%s arguments=%s (%s)" % (i.get("call_id"), i.get("name"), (i.get("arguments") or "")[:120], ok))
    elif k == "reasoning":
        print("  reasoning: keys=%s encrypted_content=%s summary parts=%d" % (sorted(i), "yes" if i.get("encrypted_content") else "no", len(i.get("summary") or [])))
    else:
        print("  item:", k, sorted(i))
json.dump(items, open(sys.argv[1] + ".items", "w"))
' "$1"
}

# Build a request body: $1 output file, $2 JSON array of input items, $3 "tools" or "".
# The system prompt goes where sandcrab-agent puts it for this target.
SYSTEM="You are a coding agent. Use the tools."
build() {
  python3 -I -c '
import json, sys
out, model, items, with_tools, developer, system, effort, no_summary = sys.argv[1:9]
items = json.loads(items)
body = {"model": model, "stream": True, "store": False}
if developer == "1":
    items = [{"type": "message", "role": "developer", "content": [{"type": "input_text", "text": system}]}] + items
else:
    body["instructions"] = system
body["input"] = items
if with_tools:
    body["tools"] = [
        {"type": "function", "name": "bash", "description": "Run a shell command",
         "parameters": {"type": "object", "properties": {"command": {"type": "string"}}, "required": ["command"]}},
        {"type": "function", "name": "file_read", "description": "Read a file",
         "parameters": {"type": "object", "properties": {"path": {"type": "string"}}, "required": ["path"]}},
    ]
    body["tool_choice"] = "auto"
    body["parallel_tool_calls"] = True
reasoning = {"effort": effort}
if no_summary != "1":
    reasoning["summary"] = "auto"
body["reasoning"] = reasoning
body["include"] = ["reasoning.encrypted_content"]
if developer != "1":
    body["prompt_cache_key"] = "crabagent-probe"
json.dump(body, open(out, "w"))
' "$1" "$model" "$2" "$3" "$developer" "$SYSTEM" "${PROBE_EFFORT:-low}" "${PROBE_NO_SUMMARY:-0}"
}

user() { # text -> a user message item
  python3 -I -c 'import json, sys; print(json.dumps({"type": "message", "role": "user", "content": [{"type": "input_text", "text": sys.argv[1]}]}))' "$1"
}

run() { # name, request file
  local name="$1" req="$2" raw status
  raw="$(mktemp)"
  status="$(post "$req" "$key" "$raw")"
  sanitize <"$raw" >"$out/$name"
  # The follow-up needs the real items (encrypted content, call ids): kept outside $out.
  if [ "$status" = 200 ]; then cp "$raw" "$scratch/$name"; fi
  rm -f "$raw"
  echo "== $name: HTTP $status"
  if [ "$status" = 200 ]; then summarize "$scratch/$name"; else head -c 600 "$out/$name"; echo; fi
}

req="$(mktemp)"
scratch="$(mktemp -d)"
trap 'rm -rf "$req" "$scratch"' EXIT

echo "# $base  model $model"

# 1. A streamed function call, then the follow-up as sandcrab-agent builds it: the reasoning
#    items without id and status, the calls, an output for each call.
ask="$(user 'Run `ls /work` with the bash tool.')"
build "$req" "[$ask]" tools
run tool_call.sse "$req"
if [ -s "$scratch/tool_call.sse.items" ]; then
  followup="$(python3 -I -c '
import json, sys
items = json.load(open(sys.argv[1]))
out = [json.loads(sys.argv[2])]
calls = [i for i in items if i.get("type") == "function_call"]
if not calls: sys.exit(1)
for i in items:
    k = i.get("type")
    if k == "reasoning" and i.get("encrypted_content"):
        out.append({"type": "reasoning", "summary": i.get("summary") or [], "encrypted_content": i["encrypted_content"]})
    elif k == "function_call":
        out.append({"type": "function_call", "call_id": i["call_id"], "name": i["name"], "arguments": i.get("arguments") or "{}"})
    elif k == "message":
        out.append({"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": p.get("text", "")} for p in i.get("content") or [] if p.get("type") == "output_text"]})
out += [{"type": "function_call_output", "call_id": c["call_id"], "output": "a.png\nb.txt"} for c in calls]
print(json.dumps(out))
' "$scratch/tool_call.sse.items" "$ask")" && {
    build "$req" "$followup" tools
    run tool_result_followup.sse "$req"
  }
fi

# 2. Parallel function calls.
build "$req" "[$(user 'In one step, call both tools at once: bash with `ls /work` and file_read with /work/README.md.')]" tools
run parallel_tool_calls.sse "$req"

# 3. Prompt caching: the same long prefix twice; compare cached_tokens in usage.
long="$(python3 -I -c 'import json; print(json.dumps({"type": "message", "role": "user", "content": [{"type": "input_text", "text": "Reference notes, keep for later. " + ("The quick brown fox jumps over the lazy dog. " * 700) + "Say ok."}]}))')"
build "$req" "[$long]" ""
run cache_first.sse "$req"
/bin/sleep 2
run cache_second.sse "$req"

# 4. Error bodies: a well-formed but fake key, an unknown model.
build "$req" "[$(user hi)]" ""
raw="$(mktemp)"
status="$(post "$req" "$fake_key" "$raw")"
sanitize <"$raw" >"$out/error_bad_key.json"; rm -f "$raw"
echo "== error_bad_key.json: HTTP $status"; head -c 600 "$out/error_bad_key.json"; echo
model="no-such-model-crabagent-probe"
build "$req" "[$(user hi)]" ""
run error_unknown_model.json "$req"

echo "# sanitized output in $out (read it before committing any of it)"
