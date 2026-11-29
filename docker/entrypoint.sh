#!/bin/sh
# Runs the web app as an unprivileged user at the lowest CPU priority (SCHED_IDLE, nice 19), so
# it never takes CPU time from audio. DANTE_CARD_GID is the host's dante-card group: membership
# lets it reach the agent socket in /run/dante-card.
set -eu
APP_UID="${PUID:-10001}"
APP_GID="${PGID:-10001}"
CARD_GID="${DANTE_CARD_GID:-2390}"
mkdir -p "$DANTE_CARD_DATA_DIR"
if [ "$(id -u)" = 0 ]; then
  chown -R "$APP_UID:$APP_GID" "$DANTE_CARD_DATA_DIR"
  chmod 0700 "$DANTE_CARD_DATA_DIR"
  exec setpriv --reuid="$APP_UID" --regid="$APP_GID" --groups="$CARD_GID" \
    chrt --idle 0 nice -n 19 dante-card-web "$@"
fi
exec chrt --idle 0 nice -n 19 dante-card-web "$@"
