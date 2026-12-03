#!/bin/sh
# Custom image: a pinned Debian base + the released crabd, no sudo, pushed to the provider's
# registry with plain Docker, then booted by digest.
#   sh 06-image.sh probe|team|build|push|create|inspect|end
#
# On 2026-12-02 only `probe`, `team`, `build` and `push` ran, and `push` failed at `docker login`
# (see RESULTS.md). `create`, `inspect` and `end` are what the next attempt runs once a
# credential the registry accepts exists; they have NOT been run.
#
# The registry path is <team slug>/<project slug>/<repository>: set VC_REG_TEAM and
# VC_REG_PROJECT. Ids are not accepted there ("invalid team slug").
D=$(dirname "$0")
O=${VC_OUT:-$D/out}
W=$O/work
vc() { python3 "$D/vc.py" "$@" --quiet; }
S='/v2/sandboxes/sessions/{c.session}'
REG=vcr.vercel.com
REPO=sc-contract-crabd
BASE='debian:trixie-20261104-slim@sha256:a72b4433de1cf7d6bae0c4cee74d0547f58601a643b3375f070c51600d63b6b2'
REF="$REG/${VC_REG_TEAM:-missing-team-slug}/${VC_REG_PROJECT:-missing-project-slug}/$REPO"
# Every line a registry tool prints goes through this: no id or slug reaches the terminal.
clean() { sed -e "s|${VC_REG_TEAM:-missing-team-slug}|<TEAM>|g" -e "s|${VC_REG_PROJECT:-missing-project-slug}|<PROJECT>|g" -e "s|$VERCEL_TEAM_ID|<TEAM_ID>|g" -e "s|$VERCEL_PROJECT_ID|<PROJECT_ID>|g"; }
sh_cmd() { # sh_cmd <fixture name> <shell text> [extra json members, leading comma]
  python3 -c 'import json,sys; print(json.dumps({"command":"sh","args":["-c",sys.argv[1]],"wait":True,"logs":True}))' "$2" |
    sed "s/}\$/$3}/" >"$W/cmd.json"
  vc "$1" POST "$S/cmd" --json "$(cat "$W/cmd.json")" --stream
}

case "$1" in
probe)
  # What the registry asks for, and whether an account token is accepted as a password.
  curl -sS -o /dev/null -D - "https://$REG/v2/" | grep -iE '^(HTTP|www-authenticate|docker-distribution)' |
    sed -E 's/realm="[^"]*"/realm="<redacted>"/'
  printf 'user = "%s:%s"\n' "$VERCEL_TEAM_ID" "$VERCEL_TOKEN" |
    curl -sS -q --config - -o /dev/null -w 'basic auth, team id as user -> %{http_code}\n' "https://$REG/v2/"
  ;;
team)
  # Can the token look up the team slug the registry path needs?
  vc err-403-team-get GET '/v2/teams/{team}' --no-team
  ;;
build)
  rm -rf "$W/img" && mkdir -p "$W/img" && cp "$W/up2/crabd" "$W/img/crabd" && chmod 755 "$W/img/crabd"
  printf 'FROM %s\nCOPY crabd /opt/sandcrab/crabd\nWORKDIR /workspace\n' "$BASE" >"$W/img/Dockerfile"
  docker build --platform linux/amd64 --provenance=false -t "$REPO:spike" "$W/img" 2>&1 | tail -3
  docker image inspect "$REPO:spike" --format '{{.Os}}/{{.Architecture}} size={{.Size}} user="{{.Config.User}}"'
  ;;
push)
  printf '%s' "$VERCEL_TOKEN" | docker login "$REG" --username "$VERCEL_TEAM_ID" --password-stdin 2>&1 | clean | tail -1
  docker tag "$REPO:spike" "$REF:spike" 2>&1 | clean
  docker push "$REF:spike" 2>&1 | clean | tail -6
  docker image inspect "$REF:spike" --format '{{range .RepoDigests}}{{println .}}{{end}}' 2>/dev/null |
    grep "^$REF@" | sed 's/.*@//' >"$W/digest"
  cat "$W/digest"
  ;;
create)
  # NOT RUN. Straight after a push the image may still be preparing: each refusal creates nothing.
  DG=$(cat "$W/digest")
  vc "${2:-create-custom-image-by-digest}" POST /v2/sandboxes --save c --json '{"projectId":"{project}","name":"sc-contract-c","image":"'"$REPO@$DG"'","ports":[7070],"timeout":300000,"resources":{"vcpus":1},"region":"iad1","networkPolicy":{"mode":"deny-all"},"persistent":false,"tags":{"sandcrab":"contract-spike"}}'
  ;;
inspect)
  # NOT RUN. Which user, is there a root path without sudo, does crabd start.
  sh_cmd custom-image-identity 'id; echo "home=$HOME cwd=$(pwd)"; command -v sudo || echo "no sudo binary"; head -2 /etc/os-release; ls -ln /opt/sandcrab/crabd; /opt/sandcrab/crabd --version; ls -ld /workspace /tmp; touch /workspace/x && echo "workspace writable"; cat /proc/1/comm'
  sh_cmd custom-image-sudo-true 'id; mkdir -p /srv/sc-root-only && echo "root mkdir ok"' ',"sudo":true'
  ;;
end)
  # The first two lines are NOT RUN (no sandbox 3 existed); the Docker cleanup ran.
  vc custom-image-stop POST "$S/stop" --header 'Content-Type: application/json'
  vc custom-image-delete DELETE '/v2/sandboxes/{c.name}?projectId={project}'
  docker logout "$REG" | tail -1
  docker image rm "$REPO:spike" "$REF:spike" >/dev/null 2>&1
  docker image prune -f >/dev/null 2>&1
  docker images --format '{{.Repository}}' | grep -c "$REPO"
  ;;
esac
