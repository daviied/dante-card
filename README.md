# Dante Card

Raspberry Pi 5 as a Dante card for the Behringer X32 (X-USB).

## Features
1. Dante <-> X-USB bridge (32x32)
2. Spotify (own Dante device)
3. Own Dante Controller (installable web app)
4. Clock source: console
5. Clock source: Raspberry Pi
6. Clock source: other Dante device
7. Clock mode: Auto or manual
8. MIDI over network (RTP-MIDI)
9. Bluetooth sources and destinations (one Dante device per paired device)
10. USB audio card in and out (own Dante device)
11. Spotify, USB card and Bluetooth show as separate Dante devices
12. Recall routing presets via OSC (Home Assistant, Companion)
13. Routing changes via OSC
14. Simple mixer, 8 stereo inputs, one mix on 4 stereo outputs (own level and 24-band graphic EQ each) on a "Mixer" Dante device; levels and mutes from a USB MIDI controller (learned)

## Layout
- Audio engine: native systemd services on the Pi (`dante-card` binary; real-time core 3).
- Web app (Dante Controller, presets, clock, mixer, sources) and OSC server: Docker container
  `ghcr.io/daviied/dante-card-web`. It talks to the native agent through `/run/dante-card/agent.sock`.

## Install
1. Pi 5, 64-bit Ubuntu Server or Raspberry Pi OS Lite, wired Ethernet on the Dante network.
2. On the Pi: `git clone https://github.com/daviied/dante-card && cd dante-card && sudo ./scripts/install.sh`
   (builds Statime and `dante-card`, installs the services, reboot once for the CPU isolation).
3. Web app: paste `docker-compose.yml` into CasaOS (or `docker compose up -d` with a `.env`
   made from `.env.example`). Set `DANTE_CARD_PASSWORD`. If the repository is private, run
   `docker login ghcr.io` on the Pi first (a token with `read:packages`).
4. Open `http://<pi>:8080/`. To install it as an app, open it over HTTPS through your reverse proxy
   and add its domain to `DANTE_CARD_ALLOW_HOSTS`.

## OSC (UDP 9000)
| Address | Arguments | Action |
|---|---|---|
| `/dc/preset/recall` | name or number | Recall a routing preset |
| `/dc/preset/save` | name | Save the current routing |
| `/dc/mixpreset/recall` | name or number | Recall a mix preset (mixer levels) |
| `/dc/mixpreset/save` | name | Save the mixer levels as a mix preset |
| `/dc/route` | rx device, rx channel, tx device, tx channel | Make a route (channels: name or number) |
| `/dc/unroute` | rx device, rx channel | Clear a route |
| `/dc/clock/mode` | `auto` / `manual` | Clock mode |
| `/dc/clock/source` | `console` / `pi` / `dante` | Clock source (sets manual) |
| `/dc/mixer/{1-8,master}/gain` | dB | Mixer level |
| `/dc/mixer/{1-8,master}/mute` | 0 / 1 | Mixer mute |
| `/dc/mixer/out{1-4}/gain`, `/dc/mixer/out{1-4}/mute` | dB, 0/1 | Mixer output level, mute |
| `/dc/mixer/out{1-4}/eq/{1-24}` | dB (-12 to 12) | Mixer output EQ band (20 Hz to 20 kHz) |
| `/dc/mixer/out{1-4}/eq/on`, `/dc/mixer/out{1-4}/eq/flat` | 0 / 1, none | Mixer output EQ on/off, all bands to 0 dB |
| `/dc/mixer/enabled`, `/dc/spotify` | 0 / 1 | Turn the mixer or Spotify on or off |
| `/dc/status` | | Send all feedback now |

Senders get feedback for 10 minutes after their last message: `/dc/preset/current`,
`/dc/clock/mode`, `/dc/clock/source`, `/dc/clock/active`, `/dc/console`, the mixer values, and
`/dc/error` when a command fails.

Design: [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md)

License: GPL-3.0-or-later (Inferno is GPL/AGPL).

Status: in development.
