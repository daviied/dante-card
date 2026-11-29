# Dante Card: architecture

A Raspberry Pi 5 that acts as a Dante card for a Behringer X32 (through the X-USB card), plus
extra Dante devices (Spotify, USB audio card, Bluetooth, mixer) and its own Dante Controller.

License: GPL-3.0-or-later (the Inferno Dante library is GPL/AGPL).

## 1. Split: native audio, Docker web

| Part | Runs as | Why |
|---|---|---|
| Audio engine, PTP clock, MIDI, Bluetooth, Spotify | Native systemd services on the Pi | Real-time CPU core, USB, ALSA and BlueZ access, lowest latency |
| Web UI, Dante Controller, presets, OSC server | Docker container `ghcr.io/daviied/dante-card-web` (CasaOS) | Easy update; no access to audio hardware needed |

The container talks to the native side through a Unix socket:
`/run/dante-card/agent.sock` (bind-mounted into the container, group `dante-card`).

```
 Home Assistant / Companion           Browser / phone (PWA)
          | OSC (UDP 9000)                 | HTTPS via nginx -> HTTP 8080
          v                                v
 +------------------- dante-card-web (Docker, host network) ------------------+
 |  OSC server | REST API + password login | Dante Controller (mDNS + ARC)    |
 |  routing presets (/data/presets.json)                                      |
 +------------------------------|---------------------------------------------+
                                | agent.sock (JSON)
 +------------------------------v------- native (systemd) ---------------------+
 | dante-card-agent : settings, status, BT pairing, Spotify on/off, mixer gain |
 | dante-card-bridge: "X32" Dante device 32x32 <-> X-USB (core 3, SCHED_FIFO)  |
 | dante-card-devices: "Spotify", "USB-Audio", one per BT device, "Mixer"      |
 | dante-card-ptp   : clock source (console / Pi / other Dante) + auto         |
 | statime          : PTP follower with hardware timestamps                    |
 | dante-card-midi  : RTP-MIDI <-> X32 MIDI port                               |
 | dante-card-spotify (+ own PipeWire/WirePlumber) -> snd-aloop                |
 | dante-card-clock : sets wall clock at boot (no RTC battery)                 |
 +-----------------------------------------------------------------------------+
```

## 2. Repository layout

```
crates/
  core/      shared library: rings, routing tables, resampler, drift loop, ALSA streams,
             Inferno wrapper, media time, RX/TX paths, config types, agent protocol types
  card/      native binary `dante-card` (subcommands: bridge, devices, ptp, midi, agent)
  web/       container binary `dante-card-web` (controller, OSC, REST, static PWA)
web/         PWA files (HTML/JS/CSS, manifest, service worker, icons)
system/      systemd units, udev rules, modprobe, statime.toml, PipeWire config for Spotify
scripts/     install.sh (native), soloist-update.sh, wallclock.sh
docker/      Dockerfile + entrypoint for the web container
docker-compose.yml   paste into CasaOS
.github/workflows/   build web image (arm64 + amd64) and native arm64 binaries
```

Inferno, Statime and searchfire are git dependencies pinned to the commits proven on the old Pi
(Inferno `9767558e`).

## 3. Dante devices on the Pi

All devices share the Pi's IP. Inferno needs a unique process ID and port block per device.

| Device | Process ID | ARC/ports | RX | TX | Notes |
|---|---|---|---|---|---|
| X32 | 0 | standard (4440, 8700, 8800 ...) | 32 | 32 | X-USB bridge |
| USB-Audio | 1 | 14440 | 2 | 2 | USB audio card out / in; hot-plug |
| Spotify | 3 | 14460 | 0 | 2 | Soloist via snd-aloop |
| Mixer | 4 | 14470 | 16 | 8 | 8 stereo inputs -> one mix -> 4 stereo outputs; only when enabled; USB MIDI controller |
| BT slot n (n = 0..7) | 17 + n | 14600 + 10n | 2 (speaker) | 2 (phone) | one per paired device |

Port 14450 is not used: the Sound-PC's inferno-vsc uses it, and a Pi device on 14450 did not
show in Dante Controller before.

Device IDs: Inferno default (`0000` + IP + process ID). Names are editable in the web UI.

## 4. Audio paths

* **Bridge (`dante-card-bridge`)**: one real-time thread on isolated core 3, paced by the
  X-USB card (period 32, buffer 64). RX path: Dante ring -> resampler -> X32 playback. TX path:
  X32 capture -> resampler -> Dante ring. A PI drift loop on each path follows the PTP media
  clock. When the Pi leads with clock source "console", the media clock follows the console and
  the resampler ratio stays at 1.0.
* **Devices (`dante-card-devices`)**: one thread per device, same RX/TX path code, own drift
  loop per ALSA clock (USB card, Bluetooth via bluez-alsa, Spotify loopback).
  The mixer needs no resampling: it reads its RX ring and writes its TX ring on the media clock.
* **Isolation**: the bridge is its own process. A fault in Bluetooth, Spotify or the web UI
  cannot stop X32 audio.

## 5. Clock source (items 4-7)

`dante-card-ptp` owns the usrvclock socket that Inferno reads, for the life of the system.

| Source | What happens |
|---|---|
| `console` | Pi leads PTP; its rate is steered to the X32's USB clock (measured by the bridge). Other Dante gear follows the X32. |
| `pi` | Pi leads PTP on its own crystal. Bridge resamples the X32. |
| `dante` | Statime follows the best other Dante leader; the Pi never leads. |

Mode:
* **Manual**: use the source picked in the UI or by OSC.
* **Auto** (default): `dante` if another leader is on the network, else `console` if the X32 is
  connected and streaming, else `pi`. Changes have a hold time (10 s) so the source does not flap.

The active source, lock state and offset show in the UI and are sent as OSC feedback.

## 6. Dante Controller (item 3)

In the web container: mDNS discovery (`_netaudio-arc._udp`), ARC (0x27ff) to read devices and
channels, subscribe, unsubscribe and rename. Works with real Dante gear and Inferno devices.
Views: Matrix, Devices, Presets. Presets store subscriptions by device and channel **names**
(not IPs), so they survive address changes.

## 7. OSC (items 12, 13)

UDP port 9000 in the web container. Optional source-IP allow list (`DANTE_CARD_OSC_ALLOW`).
Replies and feedback go to the sender's address and port.

| Address | Args | Action |
|---|---|---|
| `/dc/preset/recall` | name (s) or number (i) | Recall a routing preset |
| `/dc/preset/save` | name (s) | Save the current routing as a preset |
| `/dc/route` | rx device, rx channel, tx device, tx channel (s s s s) | Make one route |
| `/dc/unroute` | rx device, rx channel (s s) | Clear one route |
| `/dc/clock/mode` | `auto` / `manual` (s) | Clock mode |
| `/dc/clock/source` | `console` / `pi` / `dante` (s) | Manual clock source |
| `/dc/mixer/{1-8}/gain` | dB (f) | Mixer input gain |
| `/dc/mixer/{1-8}/mute` | 0/1 (i) | Mixer input mute |
| `/dc/mixer/master/gain` | dB (f) | Mixer master gain |
| `/dc/mixer/out{1-4}/gain`, `.../mute` | dB (f), 0/1 (i) | Mixer output gain, mute |
| `/dc/spotify` | 0/1 (i) | Spotify on/off |
| `/dc/status` | none | Send all feedback now |

Channel arguments may be a name or a 1-based number. Feedback addresses: `/dc/preset/current`,
`/dc/clock/active`, `/dc/mixer/...`.

Home Assistant has no built-in OSC sender: use a `shell_command` with `oscsend`, or the
community OSC integration. Companion uses its generic OSC module.

## 8. Mixer (item 14)

Dante device "Mixer": 16 RX = inputs 1L/1R ... 8L/8R, 8 TX = outputs 1L/1R ... 4L/4R. All
outputs carry the same mix (after the master); each output has its own gain and mute. Gain and
mute per input, master and output (web UI, OSC, USB MIDI controller, mix presets). Route any
source to it with the Dante Controller, and route its TX to USB-Audio, a Bluetooth speaker or
other devices. On/off in settings.

## 9. Network MIDI (item 8)

RTP-MIDI (AppleMIDI) session "Dante Card" on UDP 5004/5005, advertised on mDNS, bridged to the
X32's ALSA MIDI port (hw:XUSB). Manual invite of peers on other subnets.

## 10. Bluetooth (item 9)

BlueZ (bluer) for pairing (120 s window from the UI), bluez-alsa for audio. Phones = source
(Dante TX), speakers/headphones = destination (Dante RX). Each paired device gets its own Dante
device slot. Bluetooth PCMs accept one opener: open once with `set_rate_near`, never probe.

## 11. Security

* Web: password login (`DANTE_CARD_PASSWORD`; the app refuses "change-me"), session cookie,
  Host allow list for the reverse proxy, rate limit on login.
* OSC: LAN only (not proxied), optional IP allow list.
* Agent socket: file permissions (root + group `dante-card`), not on the network.
* No secrets in the repo: `.env` (git-ignored) and `.env.example`.

## 12. Lessons kept from the old build

* Ubuntu Server 26.04 (Pi OS did not boot on these Pis). A/B boot: edit both
  `/boot/firmware/{current,new}/cmdline.txt`. Kernel args: `preempt=full isolcpus=3 nohz_full=3 rcu_nocbs=3`.
* No RTC battery: wall-clock service before Statime (NTS, then HTTP Date fallback).
* Inferno never reconnects to a replaced usrvclock socket: the PTP service owns it and restarts
  the audio services if it restarts.
* ALSA: `set_rate(r, Nearest)` is exact; use `set_rate_near`. EAGAIN shows as os error -11.
* Spotify: never kill the `soloist` user's PipeWire; its WirePlumber has ALSA/BlueZ monitors off.
* Use a 27 W power supply. Undervoltage gives rate spikes on USB audio.
