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
14. Simple mixer, up to 4 stereo inputs, output on a "Mixer" Dante device

## Layout
- Audio engine: native systemd services on the Pi (real-time core).
- Web UI + Dante Controller: Docker container `ghcr.io/daviied/dante-card`.

Design: [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md)

License: GPL-3.0-or-later (Inferno is GPL/AGPL).

Status: in development.
