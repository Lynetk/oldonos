#!/bin/sh
# shairport-sync run_this_after_play_ends
# Writes a stop request (the bridge applies an 8 s grace period). No waiting. Always exits 0.

DATA="${OLDONOS_DATA:-/data}"

if [ -z "${ROOM:-}" ]; then
    echo "session-end: ROOM not set, no request written" >&2
    exit 0
fi

REQ="${ROUTE_REQUEST:-$DATA/req/$ROOM.json}"

ROOM_SAFE=$(printf '%s' "$ROOM" | tr -cd 'A-Za-z0-9 _.-')
if [ -z "$ROOM_SAFE" ]; then
    echo "session-end: ROOM contains no valid characters" >&2
    exit 0
fi

DIR=$(dirname "$REQ")
[ -d "$DIR" ] || mkdir -p "$DIR" 2>/dev/null || {
    echo "session-end: cannot create $DIR" >&2
    exit 0
}

TMP="$REQ.tmp.$$"
if printf '{"action":"stop","room":"%s","ts":%s}\n' "$ROOM_SAFE" "$(date +%s)" > "$TMP" \
    && mv -f "$TMP" "$REQ"; then
    :
else
    rm -f "$TMP" 2>/dev/null
    echo "session-end: writing $REQ failed" >&2
fi
exit 0
