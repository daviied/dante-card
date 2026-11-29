#!/bin/sh
# Installs the newest Spotify Soloist build if it differs from the installed one, then restarts
# dante-card-spotify.service if it runs. Soloist builds stop working 90 days after they are built.
set -eu
case "$(uname -m)" in
    aarch64) arch=arm64 ;;
    armv7l) arch=arm32 ;;
    x86_64) arch=x86_64 ;;
    *) echo "no Soloist build for $(uname -m)" >&2; exit 1 ;;
esac
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
curl --fail --location --silent --show-error --retry 3 -o "$tmp/soloist.tar.gz" "https://soloist-builds.spotifycdn.com/soloist_release_$arch.tar.gz"
tar -xzf "$tmp/soloist.tar.gz" -C "$tmp"
test -x "$tmp/soloist"
new=$("$tmp/soloist" --version 2>&1 | head -1)
if cmp -s "$tmp/soloist" /usr/local/bin/soloist; then
    echo "Soloist is up to date: $new"
    exit 0
fi
install -m 755 "$tmp/soloist" /usr/local/bin/soloist
echo "installed Soloist $new"
systemctl try-restart dante-card-spotify.service
