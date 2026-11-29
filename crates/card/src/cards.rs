//! Sound cards the Pi can see, and stable names for them. A card can be named `hw:<id>`,
//! `hw:<index>` or by the USB port it is plugged into (`port:1-1`).

use anyhow::{bail, Result};
use serde::Serialize;

#[derive(Serialize, Debug, Clone)]
pub struct Card {
    pub index: u32,
    /// ALSA card id, as in `hw:<id>`.
    pub id: String,
    pub name: String,
    /// USB port path (e.g. `1-1`), for `port:<port>`.
    pub port: Option<String>,
    pub playback_channels: Option<u32>,
    pub capture_channels: Option<u32>,
    /// Sample rates the USB audio driver lists for the card.
    pub rates: Vec<u32>,
    /// The card has a MIDI port (for network MIDI).
    pub midi: bool,
}

/// All cards in `/proc/asound/cards`.
pub fn list() -> Vec<Card> {
    let Ok(text) = std::fs::read_to_string("/proc/asound/cards") else {
        return Vec::new();
    };
    text.lines().filter_map(parse_card_line).collect()
}

/// Parses ` 1 [XUSB           ]: USB-Audio - X-USB`; continuation lines return `None`.
fn parse_card_line(line: &str) -> Option<Card> {
    let (index, rest) = line.trim_start().split_once(' ')?;
    let index: u32 = index.parse().ok()?;
    let rest = rest.trim_start().strip_prefix('[')?;
    let (id, rest) = rest.split_once(']')?;
    let name = rest.trim_start_matches(':').trim();
    let name = name.split_once(" - ").map_or(name, |(_, n)| n).trim();
    let (playback_channels, capture_channels, rates) = stream_info(index);
    Some(Card {
        index,
        id: id.trim().to_owned(),
        name: name.to_owned(),
        port: usb_port(index),
        playback_channels,
        capture_channels,
        rates,
        midi: std::path::Path::new(&format!("/proc/asound/card{index}/midi0")).exists(),
    })
}

/// The USB port of a USB audio card: its sysfs device is the interface, named `<port>:<cfg>.<if>`.
fn usb_port(index: u32) -> Option<String> {
    let link = std::fs::read_link(format!("/sys/class/sound/card{index}/device")).ok()?;
    let name = link.file_name()?.to_str()?;
    let (port, iface) = name.split_once(':')?;
    (port.starts_with(|c: char| c.is_ascii_digit()) && iface.contains('.')).then(|| port.to_owned())
}

/// Channel counts and rates from the USB audio driver's stream description, if it has one.
fn stream_info(index: u32) -> (Option<u32>, Option<u32>, Vec<u32>) {
    let Ok(text) = std::fs::read_to_string(format!("/proc/asound/card{index}/stream0")) else {
        return (None, None, Vec::new());
    };
    parse_stream(&text)
}

fn parse_stream(text: &str) -> (Option<u32>, Option<u32>, Vec<u32>) {
    let (mut playback, mut capture) = (None, None);
    let mut rates = Vec::new();
    let mut section = None;
    for line in text.lines() {
        let t = line.trim();
        if t.starts_with("Playback:") {
            section = Some(true);
        } else if t.starts_with("Capture:") {
            section = Some(false);
        } else if let Some(n) = t.strip_prefix("Channels:").and_then(|v| v.trim().parse::<u32>().ok()) {
            match section {
                Some(true) => playback = Some(playback.map_or(n, |p: u32| p.max(n))),
                Some(false) => capture = Some(capture.map_or(n, |c: u32| c.max(n))),
                None => {}
            }
        } else if let Some(list) = t.strip_prefix("Rates:") {
            // "48000" or "44100, 48000", or a range "8000 - 96000" (continuous).
            for r in list.split([',', '-']).filter_map(|v| v.trim().parse::<u32>().ok()) {
                if !rates.contains(&r) {
                    rates.push(r);
                }
            }
        }
    }
    rates.sort_unstable();
    (playback, capture, rates)
}

/// Turns `port:<port>` into the `hw:<index>` ALSA name; anything else is passed through.
pub fn resolve(spec: &str) -> Result<String> {
    let Some(port) = spec.strip_prefix("port:") else {
        return Ok(spec.to_owned());
    };
    match list().into_iter().find(|c| c.port.as_deref() == Some(port)) {
        Some(card) => Ok(format!("hw:{}", card.index)),
        None => bail!("no sound card on USB port {port} (is the console connected and switched on?)"),
    }
}

/// The connected card that `hw:<id>`, `hw:<index>` (with or without `,<device>`) or
/// `port:<port>` names.
pub fn find(spec: &str) -> Option<Card> {
    let matches = |c: &Card| match spec.strip_prefix("port:") {
        Some(port) => c.port.as_deref() == Some(port),
        None => {
            let name = spec.strip_prefix("hw:").unwrap_or(spec);
            let name = name.split(',').next().unwrap_or(name);
            name == c.id || name == c.index.to_string()
        }
    };
    list().into_iter().find(matches)
}

/// Whether the card `spec` names is connected (any other ALSA name counts as present).
pub fn present(spec: &str) -> bool {
    if spec.starts_with("hw:") || spec.starts_with("port:") {
        find(spec).is_some()
    } else {
        true
    }
}

/// ALSA ids that are never the USB audio card: the console, the Spotify loopback, the Pi's own.
const NOT_USB_AUDIO: &[&str] = &["XUSB", "Loopback", "vc4hdmi0", "vc4hdmi1", "Headphones"];

/// The first USB audio card with both directions or at least playback that is not the console.
pub fn auto_usb_audio(console: &str) -> Option<Card> {
    let console = find(console).map(|c| c.index);
    list()
        .into_iter()
        .filter(|c| c.port.is_some() && Some(c.index) != console && !NOT_USB_AUDIO.contains(&c.id.as_str()))
        // A card with only MIDI (a control surface) is not an audio card.
        .filter(|c| c.playback_channels.is_some() || c.capture_channels.is_some())
        .max_by_key(|c| (c.playback_channels.is_some() as u8 + c.capture_channels.is_some() as u8, std::cmp::Reverse(c.index)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_card_lines() {
        let c = parse_card_line(" 1 [XUSB           ]: USB-Audio - X-USB").unwrap();
        assert_eq!((c.index, c.id.as_str(), c.name.as_str()), (1, "XUSB", "X-USB"));
        assert!(parse_card_line("                      BEHRINGER X-USB at usb-xhci-hcd.0-1, high speed").is_none());
    }

    #[test]
    fn parses_stream_rates() {
        let text = "Playback:\n  Interface 1\n    Altset 1\n    Format: S32_LE\n    Channels: 32\n    Rates: 44100, 48000\nCapture:\n  Interface 2\n    Channels: 32\n    Rates: 48000\n";
        assert_eq!(parse_stream(text), (Some(32), Some(32), vec![44100, 48000]));
    }
}
