#!/usr/bin/env bash
# Capture Jellyfin JSON fixtures into fixtures/jellyfin/ from a THROWAWAY server.
#
#   JF_URL=http://127.0.0.1:8096 JF_USER=… JF_PASS=… scripts/capture-jellyfin-fixtures.sh
#
# Expects a music library holding "Test Artist" / "Test Album" with 3 tracks
# (the tests assert on that). The access token is redacted from the captures.
set -euo pipefail
: "${JF_URL:?}" "${JF_USER:?}" "${JF_PASS:?}"
out="$(dirname "$0")/../fixtures/jellyfin"
mkdir -p "$out"
auth='MediaBrowser Client="solidified-tui", Device="fixture", DeviceId="fixture-device", Version="0.1"'
login=$(curl -sf -X POST "$JF_URL/Users/AuthenticateByName" -H 'Content-Type: application/json' \
  -H "Authorization: $auth" -d "$(python3 -c 'import json,sys;print(json.dumps({"Username":sys.argv[1],"Pw":sys.argv[2]}))' "$JF_USER" "$JF_PASS")")
tok=$(python3 -c 'import json,sys;print(json.load(sys.stdin)["AccessToken"])' <<<"$login")
uid=$(python3 -c 'import json,sys;print(json.load(sys.stdin)["User"]["Id"])' <<<"$login")
get() { curl -sf "$JF_URL$1" -H "Authorization: $auth, Token=\"$tok\"" | python3 -m json.tool > "$out/$2"; }
python3 -c 'import json,sys;d=json.load(sys.stdin);d["AccessToken"]="REDACTED";d.get("SessionInfo",{}).pop("Capabilities",None);print(json.dumps(d,indent=4))' <<<"$login" > "$out/authenticate.json"
get "/Artists/AlbumArtists?userId=$uid&SortBy=SortName" artists.json
get "/Items?userId=$uid&Recursive=true&IncludeItemTypes=MusicAlbum&SortBy=SortName" albums.json
album=$(python3 -c 'import json,sys;print(json.load(open(sys.argv[1]))["Items"][0]["Id"])' "$out/albums.json")
get "/Items?userId=$uid&Recursive=true&ParentId=$album&IncludeItemTypes=Audio&SortBy=ParentIndexNumber,IndexNumber,SortName" album-tracks.json
# Lyrics: the 3rd track needs a sidecar "03 Tone 3.lrc" (synced, 5 lines).
track3=$(python3 -c 'import json,sys;print(json.load(open(sys.argv[1]))["Items"][2]["Id"])' "$out/album-tracks.json")
get "/Audio/$track3/Lyrics" lyrics.json
curl -sf "$JF_URL/System/Info/Public" | python3 -m json.tool > "$out/system-info-public.json"
grep -rl "$tok" "$out" && { echo "token leaked into a fixture" >&2; exit 1; }
echo "captured into $out"
