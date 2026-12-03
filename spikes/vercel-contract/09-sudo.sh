#!/bin/sh
# Sandbox 2, on the side: how does the command API's `sudo: true` get root? Look at the process
# tree, then take the sudo binary away and ask again. (No custom image could be pushed with the
# spike's token, so this is the nearest evidence for "an image without sudo".)
D=$(dirname "$0")
W=${VC_OUT:-$D/out}/work
vc() { python3 "$D/vc.py" "$@" --quiet; }
S='/v2/sandboxes/sessions/{b.session}'
sh_cmd() { # sh_cmd <fixture name> <shell text> [extra json members, leading comma]
  python3 -c 'import json,sys; print(json.dumps({"command":"sh","args":["-c",sys.argv[1]],"wait":True,"logs":True}))' "$2" |
    sed "s/}\$/$3}/" >"$W/cmd.json"
  vc "$1" POST "$S/cmd" --json "$(cat "$W/cmd.json")" --stream
}
TREE='id -un; p=$$; while [ "$p" -gt 1 ]; do printf "%s <- " "$(cat /proc/$p/comm) ($(stat -c %U /proc/$p))"; p=$(awk "/^PPid/{print \$2}" /proc/$p/status); done; echo "pid 1: $(cat /proc/1/comm)"'
sh_cmd sudo-tree-plain "$TREE"
sh_cmd sudo-tree-sudo "$TREE" ',"sudo":true'
sh_cmd sudo-remove-binary 'mv "$(command -v sudo)" /usr/bin/sudo.off && echo moved; command -v sudo || echo "no sudo on PATH"' ',"sudo":true'
sh_cmd sudo-true-without-binary 'id' ',"sudo":true'
sh_cmd plain-without-sudo-binary 'id'
