#!/bin/sh
# Says what is installed, then starts the bridge.
apk list --installed 'oldonos*' 2>/dev/null | sed 's/ .*//; s/^/package /'
exec /usr/bin/oldonos "$@"
