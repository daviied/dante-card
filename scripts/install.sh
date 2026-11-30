#!/usr/bin/env bash
# Installs the Dante Card native services and Statime on a Raspberry Pi 5 (Ubuntu Server or
# Raspberry Pi OS Lite, 64-bit). The web app runs in Docker: see docker-compose.yml.
# Usage, from a checkout of this repository on the Pi:
#   sudo ./scripts/install.sh [network-interface]      (default: interface of the default route)
set -euo pipefail

if [[ $EUID -ne 0 ]]; then
    echo "run as root: sudo $0 $*" >&2
    exit 1
fi

REPO_DIR=$(cd "$(dirname "$0")/.." && pwd)
IFACE=${1:-$(ip -o -4 route show to default | awk '{print $5; exit}')}
if [[ -z "$IFACE" || ! -e /sys/class/net/$IFACE ]]; then
    echo "cannot find the Dante network interface; give it as the first argument (e.g. eth0)" >&2
    exit 1
fi
echo "==> Dante network interface: $IFACE"
# The web container joins this group to reach the agent socket; a fixed id keeps the compose file simple.
GROUP_GID=2390

# NTP daemons are off once installed, and a Pi without an RTC battery boots at an old date,
# which makes the HTTPS downloads below fail.
echo "==> Setting the wall clock"
install -D -m 755 "$REPO_DIR/scripts/wallclock.sh" /usr/local/lib/dante-card/wallclock
/usr/local/lib/dante-card/wallclock boot || true

echo "==> Installing packages"
export DEBIAN_FRONTEND=noninteractive
# A fresh system runs unattended-upgrades at first boot: wait for its apt lock.
apt-get() { command apt-get -o DPkg::Lock::Timeout=1800 "$@"; }
apt-get update
apt-get install -y build-essential git pkg-config libasound2-dev libdbus-1-dev alsa-utils curl ca-certificates
# Bluetooth audio: BlueZ, and bluez-alsa for the streams (A2DP sink for phones, source for speakers).
apt-get install -y bluez bluez-alsa-utils libasound2-plugin-bluez
# Spotify Connect: Soloist plays only through PipeWire. No pipewire-alsa/pipewire-pulse: the
# console and the other cards stay plain ALSA.
apt-get install -y --no-install-recommends pipewire wireplumber

# Builds run as the user who called sudo, with their Rust toolchain.
BUILD_USER=${SUDO_USER:-root}
BUILD_HOME=$(getent passwd "$BUILD_USER" | cut -d: -f6)
as_builder() {
    if [[ $BUILD_USER == root ]]; then
        bash -c "$1"
    else
        sudo -u "$BUILD_USER" -H bash -c "$1"
    fi
}
if [[ ! -x "$BUILD_HOME/.cargo/bin/cargo" ]]; then
    echo "==> Installing Rust (rustup) for $BUILD_USER"
    as_builder "curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal"
fi
CARGO_ENV=". \"$BUILD_HOME/.cargo/env\""

echo "==> Building Statime (Inferno fork, PTPv1)"
if [[ $BUILD_USER == root ]]; then
    STATIME_SRC=/usr/local/src/statime-inferno
else
    STATIME_SRC=$BUILD_HOME/src/statime-inferno
fi
if [[ -d "$STATIME_SRC/.git" ]]; then
    as_builder "git -C '$STATIME_SRC' pull --ff-only && git -C '$STATIME_SRC' submodule update --init --recursive" \
        || echo "warning: could not update Statime; building the existing checkout"
else
    as_builder "mkdir -p '$(dirname "$STATIME_SRC")' && git clone --recurse-submodules -b inferno-dev https://github.com/teodly/statime '$STATIME_SRC'"
fi
as_builder "$CARGO_ENV && cd '$STATIME_SRC' && cargo build --release"
install -m 755 "$STATIME_SRC/target/release/statime" /usr/local/bin/statime

if [[ -x "$REPO_DIR/dist/dante-card" ]]; then
    echo "==> Using the prebuilt dante-card in dist/"
    BIN="$REPO_DIR/dist/dante-card"
else
    echo "==> Building dante-card (first build takes ~5-10 minutes on a Pi 5)"
    as_builder "$CARGO_ENV && cd '$REPO_DIR' && cargo build --release --locked -p dante-card"
    BIN="$REPO_DIR/target/release/dante-card"
fi
install -m 755 "$BIN" /usr/local/bin/dante-card

echo "==> Installing configuration"
getent group dante-card >/dev/null || groupadd --system --gid "$GROUP_GID" dante-card
GROUP_GID=$(getent group dante-card | cut -d: -f3)
install -d -m 755 /etc/dante-card
if [[ ! -f /etc/dante-card/statime.toml ]]; then
    sed "s/@INTERFACE@/$IFACE/" "$REPO_DIR/system/statime.toml" > /etc/dante-card/statime.toml
fi
/usr/local/bin/dante-card init-config --interface "$IFACE"
install -m 644 "$REPO_DIR/system/dante-card.tmpfiles" /etc/tmpfiles.d/dante-card.conf
systemd-tmpfiles --create /etc/tmpfiles.d/dante-card.conf
for unit in "$REPO_DIR"/system/systemd/*; do
    install -m 644 "$unit" /etc/systemd/system/
done

# Spotify Connect (Soloist): its own user, and PipeWire and WirePlumber that only see an ALSA
# loopback card. A weekly timer downloads the newest Soloist (each build expires after 90 days).
id soloist >/dev/null 2>&1 || useradd --system --home-dir /var/lib/soloist --no-create-home --shell /usr/sbin/nologin --groups audio soloist
install -m 644 "$REPO_DIR/system/dante-card-loopback.conf" /etc/modprobe.d/
install -D -m 644 "$REPO_DIR/system/bluealsa-realtime.conf" /etc/systemd/system/bluealsa.service.d/50-dante-card.conf
echo snd-aloop > /etc/modules-load.d/dante-card-loopback.conf
modprobe snd-aloop || true
install -d /etc/dante-card/spotify/pipewire/pipewire.conf.d /etc/dante-card/spotify/wireplumber/wireplumber.conf.d
install -m 644 "$REPO_DIR/system/spotify/pipewire/pipewire.conf.d/50-dante.conf" /etc/dante-card/spotify/pipewire/pipewire.conf.d/
install -m 644 "$REPO_DIR/system/spotify/wireplumber/wireplumber.conf.d/50-dante.conf" /etc/dante-card/spotify/wireplumber/wireplumber.conf.d/
install -m 755 "$REPO_DIR/scripts/soloist-update.sh" /usr/local/sbin/dante-card-soloist-update
# A login session's own PipeWire would open every card, the console's too.
systemctl --global mask pipewire.socket pipewire.service wireplumber.service pipewire-pulse.socket pipewire-pulse.service 2>/dev/null || true

# Phones list the Pi as a loudspeaker, and known devices reconnect sooner.
if [[ -f /etc/bluetooth/main.conf ]]; then
    sed -i -E 's/^#?Class *=.*/Class = 0x240414/; s/^#?FastConnectable *=.*/FastConnectable = true/' /etc/bluetooth/main.conf
fi
install -m 644 "$REPO_DIR/system/90-console-usb.rules" /etc/udev/rules.d/
udevadm control --reload-rules
udevadm trigger --subsystem-match=usb --action=add

echo "==> Keeping CPU core 3 for the console bridge (takes effect after a reboot)"
# Ubuntu can keep more than one boot entry (A/B); change every cmdline.txt that lacks it.
while IFS= read -r f; do
    if ! grep -q "isolcpus=" "$f"; then
        sed -i '1s/$/ isolcpus=3 nohz_full=3 rcu_nocbs=3/' "$f"
        echo "    $f"
        NEED_REBOOT=1
    fi
done < <(find /boot/firmware -maxdepth 3 -name cmdline.txt 2>/dev/null)

echo "==> Handing the clock to Statime"
# Inferno documents conflicts with NTP daemons. The wall clock is instead set once at boot,
# before the audio clock starts (dante-card-clock.service).
for svc in systemd-timesyncd chrony chronyd ntp; do
    systemctl disable --now "$svc" 2>/dev/null || true
done

systemctl daemon-reload
systemctl enable bluetooth.service bluealsa.service dante-card-bt-nosniff.service
systemctl restart bluetooth.service bluealsa.service || true
# bluez-alsa-utils' player would take each phone's audio and play it on the default card.
systemctl disable --now bluealsa-aplay.service 2>/dev/null || true
systemctl mask bluealsa-aplay.service 2>/dev/null || true
SERVICES="cpu-performance dante-card-clock statime dante-card-ptp dante-card-bridge dante-card-devices dante-card-midi dante-card-agent"
for s in $SERVICES; do systemctl enable "$s.service"; done
systemctl start cpu-performance.service dante-card-clock.service
# Picks up a new binary on a reinstall.
for s in statime dante-card-ptp dante-card-agent dante-card-bridge dante-card-devices dante-card-midi; do
    systemctl restart "$s.service"
done
systemctl enable --now dante-card-soloist-update.timer
[[ -x /usr/local/bin/soloist ]] || /usr/local/sbin/dante-card-soloist-update || echo "WARNING: cannot download Spotify Soloist; run: sudo dante-card-soloist-update"
# The web app turns Spotify on and off and holds its API key.
systemctl try-restart dante-card-spotify.service

cat <<EOF

Done. Native services are running. Now start the web app container (CasaOS: App Store >
Custom Install > Import, paste docker-compose.yml) with DANTE_CARD_GID=$GROUP_GID.

Useful commands:
  journalctl -fu dante-card-bridge    # X32 bridge (drift, dropouts, DSP load)
  journalctl -fu dante-card-ptp       # Dante clock: source and leader
  journalctl -fu statime              # PTP follower
  journalctl -fu dante-card-devices   # USB card, Spotify, Bluetooth and mixer devices
  journalctl -fu dante-card-midi      # network MIDI
  journalctl -fu dante-card-agent     # settings and web app requests
  dante-card cards                    # sound cards with their ALSA names and USB ports
EOF
if [[ -n "${NEED_REBOOT:-}" ]]; then
    echo
    echo "Reboot once to keep core 3 free for audio: sudo reboot"
fi
