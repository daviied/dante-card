//! Settings helpers for the native services.

use dc_proto::config::{Config, CONFIG_PATH};
use log::warn;

/// The settings file, fixed up where needed; defaults if it is missing or broken.
pub fn load() -> Config {
    let mut cfg = match Config::load(CONFIG_PATH) {
        Ok(c) => c,
        Err(e) => {
            warn!("{e}; using defaults");
            Config::default()
        }
    };
    for note in cfg.sanitize() {
        warn!("settings: {note}");
    }
    cfg
}

/// A third of a second of audio: comfortably more than Dante's 40 ms maximum latency.
pub fn ring_frames(rate: u32) -> usize {
    (rate as usize / 3).next_power_of_two()
}
