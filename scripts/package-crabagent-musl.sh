#!/usr/bin/env bash
# The name of scripts/package-sandcrab-agent-musl.sh before 0.4.0, kept during 0.4.x (the
# release workflow calls it by this name). Same arguments; builds both archives,
# sandcrab-agent-* and crabagent-*.
set -euo pipefail
exec "$(dirname "$0")/package-sandcrab-agent-musl.sh" "$@"
