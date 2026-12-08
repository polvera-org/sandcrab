#!/usr/bin/env bash
# Spike #22: run both SDK scripts against the stub for every item shape and print the result table.
#
#   PYTHON=<python with py/requirements.txt installed> ./run.sh [port]
#
# Needs `npm ci` in ts/ first. Talks to 127.0.0.1 only: no real API, no key, no spend.
set -euo pipefail
cd "$(dirname "$0")"

PORT="${1:-8787}"
PYTHON="${PYTHON:-python3}"
OUT="${OUT:-results.jsonl}"

node stub.mjs "$PORT" >/dev/null &
STUB=$!
trap 'kill "$STUB" 2>/dev/null || true' EXIT
for _ in $(seq 50); do
  if node -e "fetch('http://127.0.0.1:$PORT/_log').then(()=>process.exit(0),()=>process.exit(1))"; then break; fi
  sleep 0.1
done

: >"$OUT"
for shape in ext extq mcp mcpx; do
  "$PYTHON" -I py/check.py "http://127.0.0.1:$PORT" "$shape" >>"$OUT"
  node ts/check.mjs "http://127.0.0.1:$PORT" "$shape" >>"$OUT"
done

node table.mjs "$OUT"
(cd ts && npm run -s types) && echo "ts types-check.ts: compiles (the extension type needs a cast, see the file)"
