#!/bin/sh
# Sandbox 1 of 5: every call of design section 5.2 against one sandbox, at /v2.
#   sh 03-lifecycle.sh create|files|commands|policy|end
D=$(dirname "$0")
W=${VC_OUT:-$D/out}/work
vc() { python3 "$D/vc.py" "$@" --quiet; }
S='/v2/sandboxes/sessions/{a.session}'
sh_cmd() { # sh_cmd <fixture name> <shell text> [extra json members, leading comma]
  python3 -c 'import json,sys; print(json.dumps({"command":"sh","args":["-c",sys.argv[1]],"wait":True,"logs":True}))' "$2" |
    sed "s/}\$/$3}/" >"$W/cmd.json"
  vc "$1" POST "$S/cmd" --json "$(cat "$W/cmd.json")" --stream
}
mkdir -p "$W"

case "$1" in
create)
  vc create-v2 POST /v2/sandboxes --save a --json '{"projectId":"{project}","name":"sc-contract-a","ports":[8080],"timeout":600000,"resources":{"vcpus":1},"region":"iad1","networkPolicy":{"mode":"deny-all"},"persistent":false,"tags":{"sandcrab":"contract-spike","sandcrab-instance":"0011223344556677"}}'
  vc err-create-name-taken POST /v2/sandboxes --save dup --json '{"projectId":"{project}","name":"sc-contract-a","timeout":60000,"resources":{"vcpus":1},"persistent":false}'
  vc session-get-running GET "$S"
  vc sandbox-get-by-name GET '/v2/sandboxes/{a.name}?projectId={project}'
  vc list-by-prefix GET '/v2/sandboxes?project={project}&namePrefix=sc-contract-&sortBy=name&limit=10'
  vc list-by-tag GET '/v2/sandboxes?project={project}&tags=sandcrab:contract-spike&limit=10'
  ;;
files)
  # A tar.gz with a 0600 token file and an executable, extracted beneath x-cwd.
  rm -rf "$W/up" && mkdir -p "$W/up/sc" && (umask 077; echo "not-a-real-token" >"$W/up/sc/token")
  printf '#!/bin/sh\necho prepared\n' >"$W/up/sc/prepare.sh" && chmod 755 "$W/up/sc/prepare.sh"
  ln -s /etc/passwd "$W/up/sc/link"
  tar -C "$W/up" -czf "$W/up.tar.gz" sc
  vc fs-write POST "$S/fs/write" --file "$W/up.tar.gz" --ctype application/gzip --header 'x-cwd: /tmp'
  vc fs-write-root-owned-dir POST "$S/fs/write" --file "$W/up.tar.gz" --ctype application/gzip --header 'x-cwd: /opt'
  vc fs-write-no-cwd POST "$S/fs/write" --file "$W/up.tar.gz" --ctype application/gzip
  # Extraction rules: an entry that climbs out of x-cwd.
  python3 -c 'import tarfile,io,sys
t=tarfile.open(sys.argv[1],"w:gz")
i=tarfile.TarInfo("../sc-escape"); d=b"escaped\n"; i.size=len(d); t.addfile(i,io.BytesIO(d)); t.close()' "$W/escape.tar.gz"
  mkdir -p "$W/x" && vc fs-write-dotdot-entry POST "$S/fs/write" --file "$W/escape.tar.gz" --ctype application/gzip --header 'x-cwd: /tmp/sc'
  vc fs-write-not-gzip POST "$S/fs/write" --file "$D/vc.py" --ctype application/gzip --header 'x-cwd: /tmp'
  sh_cmd cmd-after-write 'ls -ln /tmp/sc /tmp/sc-escape /opt/sc 2>&1; ls -ld /tmp/sc; pwd; ls -la . | head -20'
  ;;
commands)
  sh_cmd cmd-wait-identity 'id; echo "home=$HOME cwd=$(pwd)"; command -v sudo; cat /etc/os-release | head -2; uname -r; echo err >&2; exit 3'
  sh_cmd cmd-wait-sudo 'id; echo "home=$HOME cwd=$(pwd)"' ',"sudo":true'
  vc cmd-start-detached POST "$S/cmd" --save a --json '{"command":"sh","args":["-c","echo started; sleep 2; echo done"],"cwd":"/tmp","env":{"SC_PROBE":"1"}}'

  vc cmd-get GET "$S/cmd/{a.cmd}"
  vc cmd-get-wait GET "$S/cmd/{a.cmd}?wait=true"
  vc cmd-logs GET "$S/cmd/{a.cmd}/logs" --stream
  vc err-cmd-not-found-binary POST "$S/cmd" --json '{"command":"/no/such/binary","args":[],"wait":true}' --stream
  vc err-404-cmd GET "$S/cmd/cmd_doesnotexist"
  ;;
end)
  vc extend-timeout POST "$S/extend-timeout" --json '{"duration":60000}'
  vc err-extend-timeout-over-plan POST "$S/extend-timeout" --json '{"duration":3600000}'
  vc stop POST "$S/stop" --header 'Content-Type: application/json'
  vc session-get-after-stop GET "$S"
  vc stop-again POST "$S/stop" --header 'Content-Type: application/json'
  sleep 8
  vc session-get-stopped GET "$S"
  vc err-cmd-on-stopped POST "$S/cmd" --json '{"command":"true","args":[],"wait":true}' --stream
  vc sandbox-get-by-name-stopped GET '/v2/sandboxes/{a.name}?projectId={project}&resume=false'
  vc list-after-stop GET '/v2/sandboxes?project={project}&namePrefix=sc-contract-&sortBy=name&limit=10'
  vc delete DELETE '/v2/sandboxes/{a.name}?projectId={project}'
  vc delete-again DELETE '/v2/sandboxes/{a.name}?projectId={project}'
  vc list-after-delete GET '/v2/sandboxes?project={project}&namePrefix=sc-contract-&sortBy=name&limit=10'
  vc session-get-after-delete GET "$S"
  ;;
esac
