#!/usr/bin/env bash
# Capture /spa API response fixtures from the ddev hub into fixtures/api/.
# Needs HZ_USER / HZ_PASS for a throwaway channel: it creates posts, a comment and a like there.
set -eu
: "${HZ_USER:?set HZ_USER}" "${HZ_PASS:?set HZ_PASS}"
H=${HZ_HUB:-https://hz-ddev.ddev.site}
F="$(dirname "$(readlink -f "$0")")/../fixtures/api"; mkdir -p "$F"
J=$(mktemp); trap 'rm -f "$J"' EXIT
c() { curl -sk --max-time 30 -c "$J" -b "$J" "$@"; }
pretty() { python3 -m json.tool --no-ensure-ascii; }
csrf() { c "$H/spa/csrf" | python3 -c 'import sys,json;print(json.load(sys.stdin)["data"]["token"])'; }
post() { c -H 'Content-Type: application/json' -H "X-CSRF-Token: $(csrf)" --data "$2" "$H/spa/$1"; }

# Anonymous / error shapes
c "$H/spa/network" | pretty > "$F/error-401-network.json"
c "$H/spa/nav" | pretty > "$F/nav-anonymous.json"

# Login
TOK=$(c "$H/spa/login" | python3 -c 'import sys,json;print(json.load(sys.stdin)["data"]["token"])')
c -H 'Content-Type: application/json' --data "{\"username\":\"$HZ_USER\",\"password\":\"wrong\",\"token\":\"$TOK\"}" "$H/spa/login" | pretty > "$F/error-401-login.json"
TOK=$(c "$H/spa/login" | python3 -c 'import sys,json;print(json.load(sys.stdin)["data"]["token"])')
c -H 'Content-Type: application/json' --data "{\"username\":\"$HZ_USER\",\"password\":\"$HZ_PASS\",\"token\":\"$TOK\",\"remember\":true}" "$H/spa/login" | pretty > "$F/login-ok.json"
c -H 'Content-Type: application/json' -H 'X-CSRF-Token: nope' --data '{"body":"x"}' "$H/spa/item" | pretty > "$F/error-403-csrf.json"

# Content, only if the channel has none yet (keeps reruns from piling up posts)
NICK=$(python3 -c 'import sys,json;print(json.load(open(sys.argv[1]))["data"]["nick"])' "$F/login-ok.json")
if [ "$(c "$H/spa/network" | python3 -c 'import sys,json;print(len(json.load(sys.stdin)["data"]))')" = 0 ]; then
  post item '{"body":"First fixture post with [b]bold[/b], a [url=https://example.org]link[/url] and #tag","title":"Fixture one","mimetype":"text/bbcode"}' | pretty > "$F/item-create.json"
  post item '{"body":"Second post, *markdown* input","mimetype":"text/markdown"}' > /dev/null
  MID=$(python3 -c 'import sys,json;print(json.load(open(sys.argv[1]))["data"]["post"]["mid"])' "$F/item-create.json")
  EMID=$(python3 -c 'import sys,urllib.parse;print(urllib.parse.quote(sys.argv[1],safe=""))' "$MID")
  post "item/$EMID/comment" '{"body":"A [i]comment[/i]"}' | pretty > "$F/item-comment.json"
  post "item/$EMID/like" '{}' | pretty > "$F/item-like.json"
fi
post "item/does-not-exist/like" '{}' | pretty > "$F/error-200-item.json"

c "$H/spa/nav" | pretty > "$F/nav.json"
c "$H/spa/network" | pretty > "$F/network-page.json"
c "$H/spa/network?order=commented&start=10" | pretty > "$F/network-empty-page.json"
MID=$(python3 -c 'import sys,json;d=json.load(open(sys.argv[1]))["data"];print([i for i in d if i["item_thread_top"]][-1]["mid"])' "$F/network-page.json")
EMID=$(python3 -c 'import sys,urllib.parse;print(urllib.parse.quote(sys.argv[1],safe=""))' "$MID")
c "$H/spa/item/$EMID/comments" | pretty > "$F/item-comments.json"
ls -1 "$F"
