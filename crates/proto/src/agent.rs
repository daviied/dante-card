//! The agent's control protocol: one JSON request per line on a Unix stream socket, answered
//! by one JSON line. The web container is the client; the agent forwards Bluetooth and live
//! mixer requests to the devices service on the same protocol.

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const RUN_DIR: &str = "/run/dante-card";
pub const AGENT_SOCKET: &str = "/run/dante-card/agent.sock";
pub const DEVICES_SOCKET: &str = "/run/dante-card/devices.sock";

/// Status file each service rewrites about once per second.
pub fn status_path(service: &str) -> String {
    format!("{RUN_DIR}/{service}.json")
}

/// Native services the agent may restart or show the log of.
pub const SERVICES: &[(&str, &str)] = &[
    ("bridge", "dante-card-bridge.service"),
    ("devices", "dante-card-devices.service"),
    ("ptp", "dante-card-ptp.service"),
    ("statime", "statime.service"),
    ("midi", "dante-card-midi.service"),
    ("spotify", "dante-card-spotify.service"),
    ("agent", "dante-card-agent.service"),
];

pub fn unit_of(service: &str) -> Option<&'static str> {
    SERVICES.iter().find(|(s, _)| *s == service).map(|(_, u)| *u)
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Request {
    /// Every service's status in one object.
    Status,
    GetConfig,
    /// RFC 7386 merge patch on the settings file.
    Patch { patch: Value },
    /// Live mixer change (saved to the settings file shortly after). `output` 1-4, else `input`
    /// 1-8, else the master.
    Mixer {
        #[serde(default)]
        input: Option<usize>,
        /// An output (1-4) instead of an input or the master.
        #[serde(default)]
        output: Option<usize>,
        #[serde(default)]
        gain_db: Option<f64>,
        #[serde(default)]
        mute: Option<bool>,
    },
    /// Live change of a mixer output's graphic EQ (saved shortly after): one band (1-24),
    /// all bands, and/or on/off.
    MixerEq {
        output: usize,
        #[serde(default)]
        band: Option<usize>,
        #[serde(default)]
        gain_db: Option<f64>,
        #[serde(default)]
        bands: Option<Vec<f64>>,
        #[serde(default)]
        on: Option<bool>,
    },
    /// Save a mixer change already made live by the devices service (a MIDI controller).
    MixerNote {
        #[serde(default)]
        input: Option<usize>,
        #[serde(default)]
        output: Option<usize>,
        #[serde(default)]
        gain_db: Option<f64>,
        #[serde(default)]
        mute: Option<bool>,
    },
    /// Map the next control moved on the MIDI controller to `target` ("1".."8", "master").
    /// No target cancels.
    MixerLearn {
        #[serde(default)]
        target: Option<String>,
        #[serde(default)]
        action: Option<crate::config::MidiAction>,
        /// For a preset button: the preset's name.
        #[serde(default)]
        preset: Option<String>,
    },
    /// Save the mixer's current levels as a mix preset (replaces one of the same name).
    MixPresetSave { name: String },
    /// Recall a mix preset by name or 1-based number.
    MixPresetRecall { name: String },
    MixPresetDelete { name: String },
    /// The last routing-preset button press on the MIDI controller (the web container polls it).
    MidiEvent,
    BtList,
    /// Accept pairing for this many seconds (0 = stop).
    BtPairable { seconds: u32 },
    /// Pair with a nearby speaker found while pairing is open.
    BtPair { address: String },
    BtConnect { address: String },
    BtDisconnect { address: String },
    BtForget { address: String },
    /// Rename a Bluetooth device's Dante device or set its level.
    BtUpdate {
        address: String,
        #[serde(default)]
        name: Option<String>,
        #[serde(default)]
        level_db: Option<f64>,
    },
    /// The Spotify Soloist API key (stored outside the settings file, root only).
    SpotifyKey { key: String },
    Restart { service: String },
    Log { service: String, lines: usize },
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Response {
    pub ok: bool,
    #[serde(default)]
    pub data: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl Response {
    pub fn ok(data: Value) -> Self {
        Self { ok: true, data, error: None }
    }

    pub fn err(msg: impl Into<String>) -> Self {
        Self { ok: false, data: Value::Null, error: Some(msg.into()) }
    }
}

/// Requests larger than this are refused.
pub const MAX_LINE: usize = 256 * 1024;

#[cfg(unix)]
pub fn call(socket: &str, req: &Request, timeout: std::time::Duration) -> std::io::Result<Response> {
    use std::io::{BufRead, BufReader, Error, ErrorKind, Read, Write};
    let mut s = std::os::unix::net::UnixStream::connect(socket)?;
    s.set_read_timeout(Some(timeout))?;
    s.set_write_timeout(Some(timeout))?;
    let mut line = serde_json::to_vec(req).map_err(|e| Error::new(ErrorKind::InvalidInput, e))?;
    line.push(b'\n');
    s.write_all(&line)?;
    let mut reader = BufReader::new(s.take(MAX_LINE as u64));
    let mut reply = String::new();
    reader.read_line(&mut reply)?;
    serde_json::from_str(&reply).map_err(|e| Error::new(ErrorKind::InvalidData, e))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn requests_use_op_tags() {
        let r: Request = serde_json::from_value(json!({"op": "mixer", "input": 2, "gain_db": -6.0})).unwrap();
        assert_eq!(r, Request::Mixer { input: Some(2), output: None, gain_db: Some(-6.0), mute: None });
        let s = serde_json::to_value(Request::BtPairable { seconds: 120 }).unwrap();
        assert_eq!(s, json!({"op": "bt_pairable", "seconds": 120}));
    }
}
