#!/usr/bin/env bash
# The name of scripts/package-crab-musl.sh in 0.4.x, kept during 0.5.x for callers that still
# use it. Same arguments; builds both archives, crab-* and sandcrab-agent-*.
set -euo pipefail
exec "$(dirname "$0")/package-crab-musl.sh" "$@"
