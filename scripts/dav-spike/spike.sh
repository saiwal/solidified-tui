#!/usr/bin/env bash
# DAV spike against ddev. Writes only under /dav/$HZ_USER/utsukta-spike/.
set -u
D="$(dirname "$(readlink -f "$0")")"; : "${HZ_USER:?set HZ_USER}" "${HZ_PASS:?set HZ_PASS}"; W=$(mktemp -d); trap "rm -rf $W" EXIT; cd "$W"
H=https://hz-ddev.ddev.site; B="$H/dav/$HZ_USER"; R="$B/utsukta-spike"
F="$D/../../fixtures/dav"; mkdir -p "$F"
c() { curl -sk --max-time 60 -u "$HZ_USER:$HZ_PASS" "$@"; }
st() { echo "## $1"; shift; c -o /tmp/.b -D /tmp/.h -w "%{http_code}\n" "$@" | sed 's/^/status=/'; grep -iE "^(etag|last-modified|content-range|content-length|accept-ranges|location|dav):" /tmp/.h; }
PROPS='<?xml version="1.0"?><d:propfind xmlns:d="DAV:" xmlns:cs="http://calendarserver.org/ns/" xmlns:oc="http://owncloud.org/ns"><d:prop><d:getetag/><d:getlastmodified/><d:getcontentlength/><d:resourcetype/><d:getcontenttype/><cs:getctag/><oc:checksums/><d:quota-used-bytes/><d:quota-available-bytes/></d:prop></d:propfind>'
pf() { c -X PROPFIND -H "Depth: $2" -H 'Content-Type: application/xml' --data "$PROPS" "$1"; }

st "OPTIONS auth" -X OPTIONS "$B/"; grep -iE "^(allow|dav|accept-ranges)" /tmp/.h
pf "$B/" 0 > $F/propfind-root-depth0.xml
pf "$B/" 1 > $F/propfind-root-depth1.xml
c -X PROPFIND -H 'Depth: 0' "$B/" > $F/propfind-root-allprop.xml
st "PROPFIND Depth infinity" -X PROPFIND -H 'Depth: infinity' "$B/"

c -X DELETE "$R/" >/dev/null   # leftovers from a previous run
st "MKCOL" -X MKCOL "$R/"
st "MKCOL again" -X MKCOL "$R/"
st "MKCOL nested without parent" -X MKCOL "$R/a/b/"
pf "$R/" 0 > $F/propfind-spike-empty.xml

head -c 3000000 /dev/urandom > big.bin; printf 'hello world 0123456789\n' > small.txt
st "PUT If-None-Match:* (create)" -T small.txt -H 'If-None-Match: *' "$R/small.txt"
st "PUT If-None-Match:* (exists)" -T small.txt -H 'If-None-Match: *' "$R/small.txt"
pf "$R/small.txt" 0 > $F/propfind-file.xml
ET=$(c -I "$R/small.txt" | grep -i '^etag:' | cut -d' ' -f2 | tr -d '\r'); echo "etag(head)=$ET"
st "HEAD" -I "$R/small.txt"
st "GET Range 0-4" -H 'Range: bytes=0-4' "$R/small.txt"; echo "body=$(cat /tmp/.b)"
st "GET Range + If-Range match" -H 'Range: bytes=6-10' -H "If-Range: $ET" "$R/small.txt"; echo "body=$(cat /tmp/.b)"
st "GET Range + If-Range stale" -H 'Range: bytes=6-10' -H 'If-Range: "nope"' "$R/small.txt"; echo "len=$(wc -c </tmp/.b)"
st "GET If-None-Match etag" -H "If-None-Match: $ET" "$R/small.txt"

pf "$R/" 0 > $F/propfind-spike-before.xml; sleep 2
printf 'hello world CHANGED\n' > small2.txt
st "PUT If-Match wrong" -T small2.txt -H 'If-Match: "wrong"' "$R/small.txt"
st "PUT If-Match right" -T small2.txt -H "If-Match: $ET" "$R/small.txt"
pf "$R/small.txt" 0 > $F/propfind-file-after-put.xml
pf "$R/" 0 > $F/propfind-spike-after.xml
echo "etag after=$(grep -o '<d:getetag>[^<]*' $F/propfind-file-after-put.xml | cut -d'>' -f2)"
echo "collection before/after:"; for s in before after; do echo "$s: $(grep -oE '<d:(getetag|getlastmodified)>[^<]*|<cs:getctag>[^<]*' "$F/propfind-spike-$s.xml")"; done
echo "root lastmodified after child change:"; pf "$B/" 0 | grep -oE '<d:(getetag|getlastmodified)>[^<]*'

st "PUT 3MB" -T big.bin "$R/big.bin"
c -o big.dl "$R/big.bin"; cmp -s big.bin big.dl && echo "3MB roundtrip OK" || echo "3MB roundtrip MISMATCH"
st "PUT chunked (no length)" -H 'Transfer-Encoding: chunked' -T - "$R/chunked.txt" < small.txt
c "$R/chunked.txt" | cmp -s - small.txt && echo "chunked roundtrip OK" || echo "chunked roundtrip MISMATCH"
st "PUT zero bytes" -T /dev/null "$R/empty.txt"

for n in 'Ünïcödé.txt' 'with space.txt' 'Case.txt' 'case.txt' 'CON.txt' '.hidden'; do
  st "PUT name '$n'" -T small.txt "$R/$(python3 -c 'import sys,urllib.parse;print(urllib.parse.quote(sys.argv[1]))' "$n")"
done
printf 'nfd' > nfd.txt; st "PUT NFD name" -T nfd.txt "$R/$(python3 -c 'import unicodedata,urllib.parse;print(urllib.parse.quote(unicodedata.normalize("NFD","Ünïcödé-nfd.txt")))')"
pf "$R/" 1 > $F/propfind-spike-depth1.xml
echo "listing:"; grep -oE '<d:href>[^<]*' $F/propfind-spike-depth1.xml

st "MOVE no overwrite onto existing" -X MOVE -H "Destination: $R/big.bin" -H 'Overwrite: F' "$R/small.txt"
st "MOVE rename" -X MOVE -H "Destination: $R/moved.txt" "$R/small.txt"
st "GET moved" "$R/moved.txt"; echo "body=$(cat /tmp/.b)"
pf "$R/moved.txt" 0 | grep -oE '<d:getetag>[^<]*' | sed 's/^/etag after move: /'
st "MKCOL sub" -X MKCOL "$R/sub/"
st "MOVE into sub" -X MOVE -H "Destination: $R/sub/moved.txt" "$R/moved.txt"
st "COPY" -X COPY -H "Destination: $R/copy.txt" "$R/sub/moved.txt"
st "DELETE file" -X DELETE "$R/copy.txt"
st "DELETE missing" -X DELETE "$R/copy.txt"
st "GET deleted" "$R/copy.txt"

# Session cookie against DAV
J=jar.txt; rm -f $J
TOK=$(curl -sk -c $J -b $J $H/spa/login | python3 -c 'import sys,json;print(json.load(sys.stdin)["data"]["token"])')
curl -sk -c $J -b $J -H 'Content-Type: application/json' --data "{\"username\":\"$HZ_USER\",\"password\":\"$HZ_PASS\",\"token\":\"$TOK\"}" $H/spa/login; echo
echo "## PROPFIND with session cookie only"; curl -sk -b $J -o /dev/null -w "status=%{http_code}\n" -X PROPFIND -H 'Depth: 0' "$B/"
echo "## GET with session cookie only"; curl -sk -b $J -o /dev/null -w "status=%{http_code}\n" "$R/big.bin"

# Guest view via /cloud (anonymous) of the private spike folder
echo "## anon PROPFIND /cloud spike"; curl -sk -o /dev/null -w "status=%{http_code}\n" -X PROPFIND -H 'Depth: 1' "$H/cloud/$HZ_USER/utsukta-spike/"
echo "## auth PROPFIND /cloud == /dav?"; c -X PROPFIND -H 'Depth: 0' -o /dev/null -w "status=%{http_code}\n" "$H/cloud/$HZ_USER/"

st "DELETE spike collection" -X DELETE "$R/"
st "PROPFIND after delete" -X PROPFIND -H 'Depth: 0' "$R/"
