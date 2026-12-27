#!/bin/sh
# shairport-sync run_this_before_play_begins
# Writes a start request for the bridge and waits up to 2 s for its acknowledgement.
# Always exits 0 so playback is never blocked.
# Environment (set by the supervisor): ROOM, ROUTE_REQUEST, ROUTE_ACK.

DATA="${OLDONOS_DATA:-/data}"

if [ -z "${ROOM:-}" ]; then
    echo "session-begin: ROOM not set, no request written" >&2
    exit 0
fi

REQ="${ROUTE_REQUEST:-$DATA/req/$ROOM.json}"
ACK="${ROUTE_ACK:-$DATA/ack/$ROOM}"

# Only harmless characters in the room key (JSON-safe)
ROOM_SAFE=$(printf '%s' "$ROOM" | tr -cd 'A-Za-z0-9 _.-')
if [ -z "$ROOM_SAFE" ]; then
    echo "session-begin: ROOM contains no valid characters" >&2
    exit 0
fi

DIR=$(dirname "$REQ")
[ -d "$DIR" ] || mkdir -p "$DIR" 2>/dev/null || {
    echo "session-begin: cannot create $DIR" >&2
    exit 0
}

# Remove an old acknowledgement so only a fresh one counts
rm -f "$ACK" 2>/dev/null

TMP="$REQ.tmp.$$"
if printf '{"action":"start","room":"%s","ts":%s}\n' "$ROOM_SAFE" "$(date +%s)" > "$TMP" \
    && mv -f "$TMP" "$REQ"; then
    :
else
    rm -f "$TMP" 2>/dev/null
    echo "session-begin: writing $REQ failed" >&2
    exit 0
fi

# Wait up to 2 s for the acknowledgement (20 x 0.1 s; fallback: whole seconds)
if sleep 0.1 2>/dev/null; then
    i=0
    while [ "$i" -lt 20 ]; do
        [ -e "$ACK" ] && exit 0
        sleep 0.1
        i=$((i + 1))
    done
else
    i=0
    while [ "$i" -lt 2 ]; do
        [ -e "$ACK" ] && exit 0
        sleep 1
        i=$((i + 1))
    done
fi
exit 0
