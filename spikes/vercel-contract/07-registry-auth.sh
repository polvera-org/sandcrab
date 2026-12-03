#!/bin/sh
# Which credentials the provider's registry accepts on GET /v2/ (status codes only).
REG=https://vcr.vercel.com/v2/
try() { # try <label> <curl config line>
  printf '%s\n' "$2" | curl -sS -q --config - -o /dev/null -w "$1 -> %{http_code}\n" "$REG"
}
curl -sS -q -o /dev/null -w 'no credentials -> %{http_code}\n' "$REG"
try 'basic, team id + wrong password' "user = \"$VERCEL_TEAM_ID:wrong-password-for-the-contract-spike\""
try 'basic, team id + account token ' "user = \"$VERCEL_TEAM_ID:$VERCEL_TOKEN\""
try 'basic, "oidc" + account token  ' "user = \"oidc:$VERCEL_TOKEN\""
try 'basic, project id + account token' "user = \"$VERCEL_PROJECT_ID:$VERCEL_TOKEN\""
try 'bearer account token           ' "header = \"Authorization: Bearer $VERCEL_TOKEN\""
# The body of the refusal for the account token.
printf 'user = "%s:%s"\n' "$VERCEL_TEAM_ID" "$VERCEL_TOKEN" | curl -sS -q --config - "$REG" | head -c 300 |
  sed -e "s|$VERCEL_TEAM_ID|<TEAM_ID>|g" -e "s|$VERCEL_PROJECT_ID|<PROJECT_ID>|g"
echo
