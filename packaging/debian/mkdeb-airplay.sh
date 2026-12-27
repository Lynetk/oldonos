#!/bin/bash
# The package oldonos-airplay: shairport-sync and nqptp with our patches. Both in one, as they share a memory layout.
# Runs in the Dockerfile stage "oldonos-airplay-build", on top of what the stage "build" left in /pkg.
# mkdeb-airplay.sh <shairport-sync version> <nqptp version> <revision: raise it when only a patch changes>
set -euo pipefail
root=/pkg/oldonos-airplay version="$1+nqptp$2-$3" arch=$(dpkg --print-architecture) work=$(mktemp -d)
mkdir -p "$root/DEBIAN" "$work/debian" /out-oldonos
for part in nqptp shairport-sync; do tar -C "/pkg/$part" --exclude=./DEBIAN -cf - . | tar -C "$root" -xf -; done
printf 'Source: oldonos-airplay\n\nPackage: oldonos-airplay\nArchitecture: any\n' >"$work/debian/control"
libs=$(cd "$work" && dpkg-shlibdeps -O "$root/usr/bin/nqptp" "$root/usr/bin/shairport-sync" | sed -n 's/^shlibs:Depends=//p')
[ -n "$libs" ] || { echo "no dependencies computed" >&2; exit 1; }
cat >"$root/DEBIAN/control" <<C
Package: oldonos-airplay
Version: $version
Architecture: $arch
Maintainer: oldonos <root@localhost>
Depends: $libs, avahi-daemon, init-system-helpers
Conflicts: nqptp, shairport-sync
Breaks: oldonos (<< 0.1.1)
Replaces: oldonos (<< 0.1.1)
Section: sound
Description: AirPlay 2 receiver for oldonos
 shairport-sync and its clock nqptp, both patched for oldonos, which starts one receiver for each room.
C
cat >"$root/DEBIAN/postinst" <<'S'
#!/bin/sh
set -e
# a bridge that runs goes on with the new programs; it gives the speakers back before
if [ "$1" = configure ] && [ -d /run/systemd/system ] && systemctl -q is-active oldonos.service; then
    deb-systemd-invoke restart oldonos.service || true
fi
S
chmod 0755 "$root/DEBIAN/postinst"
dpkg-deb --root-owner-group --build "$root" "/out-oldonos/oldonos-airplay_${version}_$arch.deb"
