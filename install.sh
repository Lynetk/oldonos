#!/bin/sh
# Builds oldonos on this computer and installs it, on Debian 13, Raspberry Pi OS 13, Fedora and Alpine, 64 bit; as root:
#   ./install.sh              install, or update after "git pull"
#   ./install.sh uninstall    remove it again
# Debian gets packages (kept in debs/, those of the version before in debs-previous/), Fedora and Alpine a container.
# It takes care of the bridge alone. The packages of the system (README.md) are only looked for, and the firewall (deploy/firewall.md) is yours.
set -eu
cd "$(dirname "$0")"
LOG=/var/log/oldonos-build.log
IMAGE=localhost/oldonos
DATA=/srv/oldonos # of the container
QUADLET=/etc/containers/systemd/oldonos.container RC=/etc/init.d/oldonos COMMAND=/usr/local/bin/oldonos

say() { printf '%s\n' "$*"; }
step() { printf '%-36s ' "$1"; }
stop() { say "$*" >&2; exit 1; }
failed() { tail -n 15 $LOG >&2; stop "failed, see $LOG"; }
# no without a terminal
ask() {
    printf '%s [y/N] ' "$1"
    if [ -t 0 ]; then read -r answer; else answer=n; say "n (no terminal)"; fi
    case $answer in y | Y | yes) ;; *) return 1 ;; esac
}
default_interface() { ip -4 route show default | sed -n '1s/.* dev \([^ ]*\).*/\1/p'; }
debian() { [ "$system" = debian ]; }
alpine() { [ "$system" = alpine ]; }

find_system() {
    . /etc/os-release
    case "$ID ${VERSION_ID:-}" in
        "debian 13") system=debian ;;
        fedora*) system=fedora ;;
        alpine*) system=alpine ;;
        *) stop "$PRETTY_NAME: only Debian 13, Raspberry Pi OS 13, Fedora and Alpine. For others: \"Container\" in README.md." ;;
    esac
}

running() { if alpine; then rc-service -q "$1" status >/dev/null 2>&1; else systemctl -q is-active "$1.service"; fi; }
installed() {
    if debian; then dpkg-query -W -f '${db:Status-Abbrev}' oldonos 2>/dev/null | grep -q '^ii'
    elif alpine; then [ -e $RC ]
    else [ -e $QUADLET ]; fi
}

check_computer() {
    step "This computer"
    find_system
    case $(uname -m) in x86_64 | aarch64) ;; *) stop "$(uname -m): only 64 bit (amd64, arm64)" ;; esac
    alpine || [ -d /run/systemd/system ] || stop "needs systemd"
    say "$PRETTY_NAME, $(uname -m)"
    [ "$(awk '/MemTotal|SwapTotal/ { kb += $2 } END { print int(kb / 1024) }' /proc/meminfo)" -ge 800 ] ||
        say "  Warning: less than 800 MB of memory and swap, building may fail."
    [ "$(df -Pm /var | awk 'NR == 2 { print $4 }')" -ge 4000 ] || say "  Warning: less than 4 GB free, building may fail."
}

# only looks for them and says what to do
check_packages() {
    step "Packages"
    missing=
    need() { command -v "$1" >/dev/null 2>&1 || missing="$missing $2"; }
    need podman podman
    case $system in
        debian) need avahi-daemon avahi-daemon; need avahi-browse avahi-utils; need ip iproute2; get="apt install" ;;
        fedora) need avahi-daemon avahi; need avahi-browse avahi-tools; need ip iproute; get="dnf install" ;;
        alpine) need avahi-daemon avahi; need avahi-browse avahi-tools; need dbus-daemon dbus; get="apk add" ;;
    esac
    [ -z "$missing" ] || stop "missing. Install them first, then start this again:
  $get$missing"
    off=
    for service in $(if alpine; then echo dbus avahi-daemon cgroups; else echo avahi-daemon; fi); do running $service || off="$off $service"; done
    [ -z "$off" ] || stop "not running:$off. Start them first, then start this again:
$(for service in $off; do if alpine; then echo "  rc-update add $service && rc-service $service start"; else echo "  systemctl enable --now $service"; fi; done)"
    say "ok"
    if debian && ! ldconfig -p | grep -q 'libfdk-aac\.so\.2 '; then
        say "  Note: no AAC encoder (libfdk-aac2t64, in Debian's non-free). It works without: README.md, \"Installation\"."
    fi
    interface=$(default_interface)
    [ ! -d "/sys/class/net/${interface:-none}/wireless" ] ||
        say "  Warning: this computer is on Wi-Fi. That can congest the radio of the speakers; better use a cable."
}

# two of them disturb each other and the speakers
check_other_bridge() {
    step "Another bridge"
    if ! running oldonos && grep -q ':013F ' /proc/net/udp /proc/net/udp6 2>/dev/null; then
        stop "Something on this computer uses UDP 319: another bridge or AirPlay 2 receiver. Stop it first."
    fi
    if ! others=$(deploy/other-bridge.sh); then
        say "could not be checked"
        ask "  Never run two such bridges in one network. Is this the only one?" || stop "Nothing was installed."
        return 0
    fi
    [ -z "$others" ] || stop "found on $(echo $others). Never run two in one network: stop that one first."
    say "none found"
}

build() {
    step "Building, takes some minutes"
    if debian; then
        rm -rf debs-new
        podman build --network=host --layers=false --target oldonos -o debs-new . >>$LOG 2>&1 || failed
        # the way back is the version before, also if this one is built twice
        if [ -d debs ] && [ "$(ls debs)" != "$(ls debs-new)" ]; then rm -rf debs-previous && mv debs debs-previous; fi
        rm -rf debs && mv debs-new debs
    else
        podman build --network=host -t $IMAGE:new . >>$LOG 2>&1 || failed
    fi
    say "ok"
}

discover() {
    if debian; then
        program=$(mktemp -d)
        dpkg-deb -x debs/oldonos_*.deb "$program"
        "$program/usr/bin/oldonos" discover 2>&1 || true
        rm -rf "$program"
    else
        podman run --rm --network host --security-opt label=disable --entrypoint /usr/bin/oldonos \
            -v /run/dbus/system_bus_socket:/run/dbus/system_bus_socket -v /run/avahi-daemon/socket:/run/avahi-daemon/socket \
            $IMAGE:new discover 2>&1 || true
    fi
}

check_speakers() {
    step "Speakers"
    found=$(discover)
    rooms=$(printf '%s\n' "$found" | sed -n '/^Players/,/^$/s/^  [^"]*"\(.*\)" -> .*/\1/p')
    helpers=$(printf '%s\n' "$found" | sed -n '/^Helper candidates/,/^$/p' | grep -c '^  [0-9]' || true)
    if [ -z "$rooms" ]; then
        say "none without AirPlay found"
        ask "  Install anyway?" || stop "Nothing was installed."
        return 0
    fi
    say "$(printf '%s\n' "$rooms" | paste -s -d , - | sed 's/,/, /g')"
    [ "$helpers" -ge 2 ] || say "  Warning: only one Sonos found. There is no sound without a second one that is stopped, see README.md."
}

install_program() {
    if installed && running oldonos && oldonos --status 2>/dev/null | grep -q '● playing'; then
        ask "Music is playing and will stop. Go on?" || stop "Not installed."
    fi
    step "Installing"
    if debian; then
        DEBIAN_FRONTEND=noninteractive apt-get install -yq ./debs/*.deb >>$LOG 2>&1 || failed
        version=$(oldonos --version)
        # the package starts it, too, but does not say so if that fails
        systemctl enable --now oldonos >>$LOG 2>&1 || true
    else
        version=$(podman run --rm --network none --entrypoint /usr/bin/oldonos $IMAGE:new --version)
        new=$(podman image inspect -f '{{.Id}}' $IMAGE:new) old=$(podman image inspect -f '{{.Id}}' $IMAGE:latest 2>/dev/null || true)
        [ -z "$old" ] || [ "$old" = "$new" ] || podman tag $IMAGE:latest $IMAGE:previous
        podman tag $IMAGE:new $IMAGE:latest && podman untag $IMAGE:new $IMAGE:new
        mkdir -p $DATA "$(dirname $COMMAND)"
        install -m 755 deploy/oldonos $COMMAND
        if alpine; then
            install -m 755 deploy/oldonos.openrc $RC
            { rc-update add oldonos && rc-service oldonos restart; } >>$LOG 2>&1 || failed
        else
            mkdir -p "$(dirname $QUADLET)"
            install -m 644 deploy/oldonos.container $QUADLET
            { systemctl daemon-reload && systemctl restart oldonos; } >>$LOG 2>&1 || failed
        fi
    fi
    say "ok, $version"
}

# the program itself, not only what starts it: one that ends at once is started again and again
stays_up() {
    for _ in 1 2 3 4 5 6 7 8 9 10; do
        sleep 2
        if oldonos --log >/dev/null 2>&1; then sleep 5; oldonos --log >/dev/null 2>&1 && return 0; fi
    done
    return 1
}

install_all() {
    check_computer
    check_packages
    check_other_bridge
    build
    check_speakers
    install_program
    if alpine; then log="cat /var/log/oldonos.log"; else log="journalctl -u oldonos"; fi
    step "Service"
    stays_up || stop "does not run. Why, as root: $log"
    say "runs"
    if [ -n "$rooms" ]; then
        say "Ready. The rooms appear in the AirPlay list of the iPhone or Mac within a minute, e.g. as \"Office Sonos\"."
    else
        say "Ready, but no Sonos without AirPlay was found. oldonos goes on looking for them; they have to be in the same network."
    fi
    say "What it does, as root: oldonos --status"
    say "With a firewall, open the ports in deploy/firewall.md: without them iPhones see the rooms but cannot connect."
    if debian; then
        [ ! -d debs-previous ] || say "Back to the version before: apt install --allow-downgrades ./debs-previous/*.deb"
    elif podman image exists $IMAGE:previous; then
        say "Back to the version before: podman tag $IMAGE:previous $IMAGE:latest, then restart the service oldonos"
    fi
}

uninstall() {
    find_system
    installed || stop "oldonos is not installed."
    ask "Remove oldonos? Music in its rooms stops." || stop "Nothing was changed."
    if debian; then
        how=remove
        ! ask "Delete its settings, too (/var/lib/oldonos)?" || how=purge
        systemctl stop oldonos || true
        apt-get $how -y oldonos oldonos-airplay
        kept=", debs/ in this folder, libraries (apt autoremove)"
    else
        if alpine; then
            rc-service oldonos stop || true
            rc-update del oldonos && rm $RC
        else
            systemctl stop oldonos || true
            rm $QUADLET && systemctl daemon-reload
        fi
        rm -f $COMMAND
        podman rmi -f $IMAGE:latest $IMAGE:previous >/dev/null 2>&1 || true
        if ask "Delete its settings, too ($DATA)?"; then rm -rf $DATA; fi
        kept=
    fi
    say "Removed. Still there: the packages of the system you installed for it$kept, and images
podman used for building, about 2 GB (podman image prune -a removes all images that are not in use, also those of others)."
}

[ "$(id -u)" = 0 ] || stop "Start it as root: sudo $0 $*"
case ${1:-install} in
    install | update) install_all ;;
    uninstall) uninstall ;;
    *) stop "usage: $0 [install | uninstall]" ;;
esac
