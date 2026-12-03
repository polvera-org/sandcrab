#!/bin/sh
# Sandbox 2 of 5: WebSocket behaviour of a port URL. Created at /v3 on the managed Ubuntu image
# with "allow everything but link-local" set at create; runs the released crabd behind bridge.cjs.
#   sh 05-ws.sh fetch|create|start|conn|end
D=$(dirname "$0")
W=${VC_OUT:-$D/out}/work
vc() { python3 "$D/vc.py" "$@" --quiet; }
S='/v2/sandboxes/sessions/{b.session}'
REL=https://github.com/polvera-org/sandcrab/releases/download/v0.1.0
TGZ=sandcrab-0.1.0-x86_64-unknown-linux-gnu.tar.gz
mkdir -p "$W"

case "$1" in
fetch)
  # Downloads are untrusted data: their own empty directory, verified before use.
  rm -rf "$W/dl" && mkdir -p "$W/dl" && cd "$W/dl" || exit 1
  curl -sSfL -o "$TGZ" "$REL/$TGZ" && curl -sSfL -o SHA256SUMS "$REL/SHA256SUMS" || exit 1
  grep " $TGZ\$" SHA256SUMS | shasum -a 256 -c - || exit 1
  tar -tzf "$TGZ"
  ;;
create)
  vc create-v3-image-custom-policy POST /v3/sandboxes --save b --json '{"projectId":"{project}","name":"sc-contract-b","image":"vercel/sandbox/universal:latest","ports":[8080],"timeout":2400000,"resources":{"vcpus":1},"region":"iad1","networkPolicy":{"allow":["*"],"subnets":{"deny":["169.254.0.0/16"]}},"persistent":false,"tags":{"sandcrab":"contract-spike"}}'
  ;;
start)
  rm -rf "$W/up2" && mkdir -p "$W/up2" && (umask 077; openssl rand -hex 32 >"$W/up2/tok")
  tar -xzf "$W/dl/$TGZ" -C "$W/up2" --strip-components 1 "${TGZ%.tar.gz}/crabd" && cp "$D/bridge.cjs" "$W/up2/"
  ls "$W/up2"
  COPYFILE_DISABLE=1 tar -C "$W/up2" -czf "$W/up2.tar.gz" crabd bridge.cjs tok
  vc fs-mkdir POST "$S/fs/mkdir" --json '{"path":"/tmp/sc"}'
  vc fs-write-crabd POST "$S/fs/write" --file "$W/up2.tar.gz" --ctype application/gzip --header 'x-cwd: /tmp/sc' --max-time 300
  vc cmd-start-crabd POST "$S/cmd" --stream --json '{"command":"sh","args":["-c","cd /tmp/sc && id -un && ls -ln && mkdir -p /tmp/ws && (nohup ./crabd serve --tcp 127.0.0.1:7000 --auth-token-file tok --default-cwd /tmp/ws > crabd.log 2>&1 &) && (nohup node bridge.cjs > bridge.log 2>&1 &) && sleep 1 && cat crabd.log bridge.log | sed \"s/\\x1b\\[[0-9;]*m//g\"; cat /etc/os-release | head -2; ldd --version | head -1"],"wait":true,"logs":true}'
  ;;
conn)
  # The port URL and the crabd token, for the probe only (0600, never printed).
  python3 -c 'import json,os,sys
s=json.load(open(sys.argv[1]))["aliases"]["b"]
fd=os.open(sys.argv[3],os.O_WRONLY|os.O_CREAT|os.O_TRUNC,0o600)
os.write(fd,(s["urls"]["8080"]+" "+open(sys.argv[2]).read().strip()+"\n").encode())' "${VC_OUT:-$D/out}/state.json" "$W/up2/tok" "$W/conn"
  ls -l "$W/conn" | cut -c1-10
  ;;
end)
  vc session-get-after-timeout GET "$S"
  vc sandbox-get-after-timeout GET '/v2/sandboxes/{b.name}?projectId={project}&resume=false'
  vc list-after-timeout GET '/v2/sandboxes?project={project}&namePrefix=sc-contract-&sortBy=name&limit=10'
  ;;
esac
