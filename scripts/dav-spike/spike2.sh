#!/usr/bin/env bash
# Conditional requests and change detection, with the ETag taken from the HTTP header.
set -u
D="$(dirname "$(readlink -f "$0")")"; : "${HZ_USER:?set HZ_USER}" "${HZ_PASS:?set HZ_PASS}"; W=$(mktemp -d); trap "rm -rf $W" EXIT; cd "$W"
B="https://hz-ddev.ddev.site/dav/$HZ_USER"; R="$B/utsukta-spike"
c() { curl -sk --max-time 60 -u "$HZ_USER:$HZ_PASS" "$@"; }
st() { echo "## $1"; shift; c -o /tmp/.b -D /tmp/.h -w "%{http_code}\n" "$@" | sed 's/^/status=/'; grep -iE "^(etag|last-modified|content-range|content-length):" /tmp/.h; }
etag() { c -I "$1" | grep -i '^etag:' | cut -d' ' -f2 | tr -d '\r'; }
meta() { c -X PROPFIND -H 'Depth: 0' "$1" | grep -oE '<d:(getetag|getlastmodified|getcontentlength)>[^<]*' | sed 's/<d://' | tr '\n' ' '; echo; }

c -X DELETE "$R/" >/dev/null; c -X MKCOL "$R/" >/dev/null; c -X MKCOL "$R/sub/" >/dev/null
printf 'version one\n' > v1.txt; printf 'version two, longer\n' > v2.txt
c -T v1.txt "$R/sub/f.txt" >/dev/null
E=$(etag "$R/sub/f.txt"); echo "etag=$E"
echo "file    : $(meta "$R/sub/f.txt")"; echo "sub     : $(meta "$R/sub/")"; echo "spike   : $(meta "$R/")"

st "If-None-Match current (expect 304)" -H "If-None-Match: $E" "$R/sub/f.txt"
st "Range+If-Range current (expect 206)" -H 'Range: bytes=0-6' -H "If-Range: $E" "$R/sub/f.txt"; echo "body=$(cat /tmp/.b)"
sleep 2
st "PUT If-Match current (expect 2xx)" -T v2.txt -H "If-Match: $E" "$R/sub/f.txt"
E2=$(etag "$R/sub/f.txt"); echo "etag after content change=$E2  same=$([ "$E" = "$E2" ] && echo YES || echo no)"
echo "file    : $(meta "$R/sub/f.txt")"; echo "sub     : $(meta "$R/sub/")"; echo "spike   : $(meta "$R/")"
st "PUT If-Match old etag after change (lost-update check)" -T v1.txt -H "If-Match: $E" "$R/sub/f.txt"
c "$R/sub/f.txt"

sleep 2; c -T v1.txt "$R/sub/g.txt" >/dev/null; c -T v1.txt "$R/sub/h.txt" >/dev/null
echo "after adding g,h -> sub: $(meta "$R/sub/")"
sleep 2; c -X DELETE "$R/sub/g.txt" >/dev/null
echo "after deleting older g -> sub: $(meta "$R/sub/")"
sleep 2; c -X DELETE "$R/sub/h.txt" >/dev/null
echo "after deleting newest h -> sub: $(meta "$R/sub/")"
c -X PROPFIND -H 'Depth: 1' "$R/sub/" > "$D/../../fixtures/dav/propfind-sub-depth1.xml"
c -X DELETE "$R/" >/dev/null; echo "cleaned: $(c -o /dev/null -w '%{http_code}' -X PROPFIND -H 'Depth: 0' "$R/")"
