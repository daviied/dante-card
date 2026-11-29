#!/bin/sh
# Sets the wall clock (CLOCK_REALTIME) once at boot, for HTTPS, apt and log timestamps.
#
# NTP daemons stay off (install.sh) because Inferno warns about them. Statime's clock is based
# on CLOCK_MONOTONIC_RAW, which setting the wall clock does not touch, and dante-card-clock.service
# runs this before Statime and the bridge start and never again, so audio is never disturbed.
#
#   wallclock boot   restore the last known time, then one NTP measurement (HTTP as a fallback)
#   wallclock save   remember the time (at shutdown) and store it in the Pi 5's RTC
set -u

STAMP=/var/lib/dante-card/clock

save() {
    mkdir -p "$(dirname "$STAMP")"
    touch "$STAMP"
    # Survives a reboot; a power cut too only with an RTC battery fitted.
    [ -e /dev/rtc0 ] && hwclock --systohc 2>/dev/null
    return 0
}

ntp_once() {
    command -v chronyd >/dev/null || return 1
    # -q: set the clock once and exit. Uses chrony's own configuration (NTS on Ubuntu), which
    # normally answers within a few seconds.
    timeout 15 chronyd -q -t 12 >/dev/null 2>&1
}

http_once() {
    command -v curl >/dev/null || return 1
    for url in http://archive.ubuntu.com/ http://deb.debian.org/ http://www.raspberrypi.com/; do
        d=$(curl -sI -m 3 "$url" 2>/dev/null | sed -n 's/^[Dd]ate: //p' | tr -d '\r')
        if [ -n "$d" ] && date -u -s "$d" >/dev/null 2>&1; then
            return 0
        fi
    done
    return 1
}

case "${1:-}" in
boot)
    # Without an RTC battery the clock comes up at an old date: never start behind the last
    # shutdown.
    if [ -f "$STAMP" ]; then
        last=$(stat -c %Y "$STAMP")
        if [ "$(date +%s)" -lt "$last" ]; then
            date -s "@$last" >/dev/null && echo "clock restored to the last shutdown time"
        fi
    fi
    if [ -z "$(ip route show default 2>/dev/null)" ]; then
        echo "no network route; clock left at $(date -u)"
        exit 0
    fi
    if ntp_once; then
        echo "clock set by NTP: $(date -u)"
    elif http_once; then
        echo "NTP unreachable; clock set from an HTTP Date header: $(date -u)"
    else
        echo "no time source reachable; clock left at $(date -u)"
        exit 0
    fi
    save
    ;;
save)
    save
    ;;
*)
    echo "usage: $0 boot|save" >&2
    exit 2
    ;;
esac
