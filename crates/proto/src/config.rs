//! The settings file, `/etc/dante-card/config.json`. Only the agent writes it; every service
//! reads it at start and polls it for live changes. Missing fields take their defaults, so an
//! empty `{}` is a valid file.

use serde::{Deserialize, Serialize};

pub const CONFIG_PATH: &str = "/etc/dante-card/config.json";

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub network: Network,
    pub audio: Audio,
    pub bridge: Bridge,
    pub clock: Clock,
    pub usb_audio: UsbAudio,
    pub spotify: Spotify,
    pub mixer: Mixer,
    /// A USB MIDI controller for the mixer.
    pub mixer_midi: MixerMidi,
    /// Saved mixer levels, recalled from the web app, OSC or a MIDI button.
    pub mixer_presets: Vec<MixPreset>,
    pub bluetooth: Bluetooth,
    pub midi: Midi,
}

impl Config {
    pub fn load(path: &str) -> Result<Self, String> {
        match std::fs::read_to_string(path) {
            Ok(text) => serde_json::from_str(&text).map_err(|e| format!("{path}: {e}")),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(format!("{path}: {e}")),
        }
    }

    /// Fixes values that would break a service, and returns what it changed.
    pub fn sanitize(&mut self) -> Vec<String> {
        let mut notes = Vec::new();
        let mut fix = |cond: bool, what: &str, f: &mut dyn FnMut()| {
            if cond {
                f();
                notes.push(what.to_owned());
            }
        };
        let a = &mut self.audio;
        fix(![44_100, 48_000, 88_200, 96_000].contains(&a.sample_rate), "audio.sample_rate -> 48000", &mut || a.sample_rate = 48_000);
        fix(!(250..=10_000).contains(&a.latency_us), "audio.latency_us -> 1000", &mut || a.latency_us = 1000);
        fix(a.taps < 8 || a.taps > 64 || a.taps % 2 != 0, "audio.taps -> 32", &mut || a.taps = 32);
        fix(!(0.01..=2.0).contains(&a.loop_bw_hz), "audio.loop_bw_hz -> 0.1", &mut || a.loop_bw_hz = 0.1);
        let b = &mut self.bridge;
        fix(!(1..=64).contains(&b.channels), "bridge.channels -> 32", &mut || b.channels = 32);
        fix(!(16..=1024).contains(&b.period), "bridge.period -> 32", &mut || b.period = 32);
        fix(!(2..=8).contains(&b.periods), "bridge.periods -> 2", &mut || b.periods = 2);
        let u = &mut self.usb_audio;
        fix(!(1..=8).contains(&u.channels), "usb_audio.channels -> 2", &mut || u.channels = 2);
        let m = &mut self.mixer;
        m.inputs.resize_with(MIXER_INPUTS, MixerInput::default);
        m.outputs.resize_with(MIXER_OUTPUTS, MixerInput::default);
        for i in m.inputs.iter_mut().chain(m.outputs.iter_mut()) {
            i.gain_db = clamp_db(i.gain_db);
        }
        m.master_db = clamp_db(m.master_db);
        m.eq.resize_with(MIXER_OUTPUTS, OutputEq::default);
        for e in &mut m.eq {
            e.bands.resize(EQ_BANDS, 0.0);
            for g in &mut e.bands {
                *g = clamp_eq_db(*g);
            }
        }
        self.mixer_midi.map.retain(|e| {
            let what = match e.action {
                MidiAction::Gain | MidiAction::Mute => mixer_target(&e.target).is_some(),
                MidiAction::RoutePreset | MidiAction::MixPreset => e.preset.as_deref().is_some_and(|p| !p.trim().is_empty()),
            };
            what && e.channel < 16 && e.number < 128
        });
        let t = &mut self.mixer_midi.fader_top_db;
        *t = if t.is_finite() { t.clamp(FADER_TOP_RANGE.0, FADER_TOP_RANGE.1) } else { 10.0 };
        for p in &mut self.mixer_presets {
            p.eq.truncate(MIXER_OUTPUTS);
            for e in &mut p.eq {
                e.bands.resize(EQ_BANDS, 0.0);
                for g in &mut e.bands {
                    *g = clamp_eq_db(*g);
                }
            }
        }
        let c = &mut self.clock;
        fix(c.hold_s > 120, "clock.hold_s -> 10", &mut || c.hold_s = 10);
        for name in [&mut self.bridge.name, &mut self.usb_audio.name, &mut self.spotify.name, &mut self.mixer.name] {
            if !valid_device_name(name) {
                notes.push(format!("device name '{name}' is not valid for Dante; using a default"));
                *name = String::new();
            }
        }
        if self.bridge.name.is_empty() {
            self.bridge.name = Bridge::default().name;
        }
        if self.usb_audio.name.is_empty() {
            self.usb_audio.name = UsbAudio::default().name;
        }
        if self.spotify.name.is_empty() {
            self.spotify.name = Spotify::default().name;
        }
        if self.mixer.name.is_empty() {
            self.mixer.name = Mixer::default().name;
        }
        notes
    }
}

pub const MIXER_INPUTS: usize = 8;
/// Stereo outputs of the mixer: the same mix, each with its own level.
pub const MIXER_OUTPUTS: usize = 4;
/// Bands of each mixer output's graphic EQ, see [`eq_freqs`].
pub const EQ_BANDS: usize = 24;
/// Cut and boost limit of an EQ band.
pub const EQ_MAX_DB: f64 = 12.0;
pub const MIN_DB: f64 = -90.0;
pub const MAX_DB: f64 = 12.0;

/// Centre frequencies of the EQ bands: 20 Hz to 20 kHz in equal steps on a log scale
/// (0.43 octave apart).
pub fn eq_freqs() -> [f64; EQ_BANDS] {
    std::array::from_fn(|i| 20.0 * 1000f64.powf(i as f64 / (EQ_BANDS - 1) as f64))
}

pub fn clamp_eq_db(v: f64) -> f64 {
    if v.is_finite() {
        v.clamp(-EQ_MAX_DB, EQ_MAX_DB)
    } else {
        0.0
    }
}

pub fn clamp_db(v: f64) -> f64 {
    if v.is_finite() { v.clamp(MIN_DB, MAX_DB) } else { 0.0 }
}

/// Dante device names: 1-31 characters, letters, digits and '-', not starting or ending with '-'.
pub fn valid_device_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 31
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        && !name.starts_with('-')
        && !name.ends_with('-')
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Network {
    /// Interface for Dante and PTP (e.g. "eth0"); None = the one with the default route.
    pub interface: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Audio {
    pub sample_rate: u32,
    /// Dante latency advertised and used for subscriptions.
    pub latency_us: u32,
    /// Resampler length (even, 8-64).
    pub taps: usize,
    /// Drift loop bandwidth.
    pub loop_bw_hz: f64,
}

impl Default for Audio {
    fn default() -> Self {
        Self { sample_rate: 48_000, latency_us: 1000, taps: 32, loop_bw_hz: 0.1 }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Bridge {
    pub name: String,
    /// ALSA device of the console's USB card.
    pub device: String,
    /// Dante channels each way (the X32's X-USB card: 32).
    pub channels: usize,
    pub period: usize,
    pub periods: u32,
}

impl Default for Bridge {
    fn default() -> Self {
        Self { name: "X32".into(), device: "hw:XUSB".into(), channels: 32, period: 32, periods: 2 }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ClockMode {
    #[default]
    Auto,
    Manual,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ClockSource {
    /// The Pi leads PTP, steered to the console's USB clock.
    #[default]
    Console,
    /// The Pi leads PTP on its own crystal.
    Pi,
    /// Follow another Dante leader on the network.
    Dante,
}

impl ClockSource {
    pub fn as_str(self) -> &'static str {
        match self {
            ClockSource::Console => "console",
            ClockSource::Pi => "pi",
            ClockSource::Dante => "dante",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Clock {
    pub mode: ClockMode,
    /// Used when `mode` is manual.
    pub source: ClockSource,
    /// Auto mode: a new choice must hold this long before it is taken.
    pub hold_s: u32,
}

impl Default for Clock {
    fn default() -> Self {
        Self { mode: ClockMode::Auto, source: ClockSource::Console, hold_s: 10 }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct UsbAudio {
    pub enabled: bool,
    pub name: String,
    /// ALSA device, or "auto" = the first USB audio card that is not the console.
    pub device: String,
    /// Dante channels each way.
    pub channels: usize,
}

impl Default for UsbAudio {
    fn default() -> Self {
        Self { enabled: true, name: "USB-Audio".into(), device: "auto".into(), channels: 2 }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Spotify {
    pub enabled: bool,
    /// Its Dante device name.
    pub name: String,
    /// The name phones show in their Spotify Connect list.
    pub connect_name: String,
}

impl Default for Spotify {
    fn default() -> Self {
        Self { enabled: false, name: "Spotify".into(), connect_name: "Dante Card".into() }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct MixerInput {
    pub label: String,
    pub gain_db: f64,
    pub mute: bool,
}

impl Default for MixerInput {
    fn default() -> Self {
        Self { label: String::new(), gain_db: 0.0, mute: false }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Mixer {
    pub enabled: bool,
    pub name: String,
    pub inputs: Vec<MixerInput>,
    pub master_db: f64,
    pub master_mute: bool,
    /// Stereo outputs (the same mix, own level each).
    pub outputs: Vec<MixerInput>,
    /// Graphic EQ of each output.
    pub eq: Vec<OutputEq>,
}

/// A mixer output's graphic EQ: gain in dB per band ([`EQ_BANDS`]).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct OutputEq {
    pub on: bool,
    pub bands: Vec<f64>,
}

impl Default for OutputEq {
    fn default() -> Self {
        Self { on: true, bands: vec![0.0; EQ_BANDS] }
    }
}

impl Default for Mixer {
    fn default() -> Self {
        Self {
            enabled: false,
            name: "Mixer".into(),
            inputs: (1..=MIXER_INPUTS).map(|i| MixerInput { label: format!("Input {i}"), ..Default::default() }).collect(),
            master_db: 0.0,
            master_mute: false,
            outputs: (1..=MIXER_OUTPUTS).map(|i| MixerInput { label: format!("Out {i}"), ..Default::default() }).collect(),
            eq: vec![OutputEq::default(); MIXER_OUTPUTS],
        }
    }
}

/// One level and mute of the mixer (numbers are 1-based).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MixTarget {
    Input(usize),
    Master,
    Output(usize),
}

impl MixTarget {
    /// From a request's fields: `output` if given, else `input`, else the master.
    pub fn from_request(input: Option<usize>, output: Option<usize>) -> Result<Self, String> {
        match (output, input) {
            (Some(o), _) if (1..=MIXER_OUTPUTS).contains(&o) => Ok(Self::Output(o)),
            (Some(o), _) => Err(format!("mixer output {o} does not exist (1-{MIXER_OUTPUTS})")),
            (None, Some(i)) if (1..=MIXER_INPUTS).contains(&i) => Ok(Self::Input(i)),
            (None, Some(i)) => Err(format!("mixer input {i} does not exist (1-{MIXER_INPUTS})")),
            (None, None) => Ok(Self::Master),
        }
    }

    /// (input, output) for a request.
    pub fn fields(self) -> (Option<usize>, Option<usize>) {
        match self {
            Self::Input(i) => (Some(i), None),
            Self::Master => (None, None),
            Self::Output(o) => (None, Some(o)),
        }
    }
}

/// "1".."8" is an input, "out1".."out4" an output, "master" the master.
pub fn mixer_target(t: &str) -> Option<MixTarget> {
    match t {
        "master" => Some(MixTarget::Master),
        _ => match t.strip_prefix("out") {
            Some(o) => o.parse::<usize>().ok().filter(|o| (1..=MIXER_OUTPUTS).contains(o)).map(MixTarget::Output),
            None => t.parse::<usize>().ok().filter(|i| (1..=MIXER_INPUTS).contains(i)).map(MixTarget::Input),
        },
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MidiKind {
    Cc,
    Note,
    /// Pitch bend: Mackie Control faders (number is always 0).
    Pb,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MidiAction {
    /// A fader or knob sets the level (X32 fader law).
    Gain,
    /// A button toggles the mute.
    Mute,
    /// A button recalls a routing preset (the web container applies it).
    RoutePreset,
    /// A button recalls a mix preset.
    MixPreset,
}

/// One learned control.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MidiMap {
    /// "1".."8", "master" or "out1".."out4" (level and mute only).
    #[serde(default)]
    pub target: String,
    pub action: MidiAction,
    pub kind: MidiKind,
    /// 0-15 (MIDI channel 1-16).
    pub channel: u8,
    /// Controller or note number.
    pub number: u8,
    /// The preset a button recalls.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preset: Option<String>,
    /// An endless knob that sends steps, not positions (found when it is turned).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub relative: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct MixPresetInput {
    pub gain_db: f64,
    pub mute: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct MixPreset {
    pub name: String,
    pub inputs: Vec<MixPresetInput>,
    pub master_db: f64,
    pub master_mute: bool,
    pub outputs: Vec<MixPresetInput>,
    /// Output EQs (empty in presets saved before the EQ: recall leaves the EQ as it is).
    pub eq: Vec<OutputEq>,
}

/// A mix preset by name (any case) or 1-based number.
pub fn find_mix_preset<'a>(list: &'a [MixPreset], key: &str) -> Option<&'a MixPreset> {
    let key = key.trim();
    list.iter()
        .find(|p| p.name == key)
        .or_else(|| list.iter().find(|p| p.name.eq_ignore_ascii_case(key)))
        .or_else(|| key.parse::<usize>().ok().and_then(|n| n.checked_sub(1)).and_then(|i| list.get(i)))
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct MixerMidi {
    pub enabled: bool,
    /// ALSA card ("hw:nanoKONTROLST", "port:1-2") or "auto": the first MIDI card that is not the console.
    pub device: String,
    pub map: Vec<MidiMap>,
    /// Level of a fader (or knob) at the top, in dB ([`FADER_TOP_RANGE`]). The X32 fader law
    /// is scaled to it, so lower values give finer control.
    pub fader_top_db: f64,
}

/// Lowest and highest MIDI fader top.
pub const FADER_TOP_RANGE: (f64, f64) = (-30.0, 10.0);

impl Default for MixerMidi {
    fn default() -> Self {
        Self { enabled: true, device: "auto".into(), map: Vec::new(), fader_top_db: 10.0 }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Bluetooth {
    pub enabled: bool,
    /// Name other devices see when pairing.
    pub alias: String,
}

impl Default for Bluetooth {
    fn default() -> Self {
        Self { enabled: true, alias: "Dante Card".into() }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Midi {
    pub enabled: bool,
    /// RTP-MIDI session name.
    pub name: String,
    /// Control port (data port = port + 1).
    pub port: u16,
    /// ALSA raw MIDI device of the console.
    pub device: String,
    /// Peers to invite, "host:port" (for devices on other subnets).
    pub peers: Vec<String>,
}

impl Default for Midi {
    fn default() -> Self {
        Self { enabled: true, name: "Dante Card".into(), port: 5004, device: "hw:XUSB".into(), peers: Vec::new() }
    }
}

/// RFC 7386 JSON merge patch.
pub fn merge_patch(target: &mut serde_json::Value, patch: &serde_json::Value) {
    use serde_json::Value;
    match patch {
        Value::Object(p) => {
            if !target.is_object() {
                *target = Value::Object(Default::default());
            }
            let t = target.as_object_mut().unwrap();
            for (k, v) in p {
                if v.is_null() {
                    t.remove(k);
                } else {
                    merge_patch(t.entry(k.clone()).or_insert(Value::Null), v);
                }
            }
        }
        other => *target = other.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn empty_file_gives_defaults() {
        let c: Config = serde_json::from_str("{}").unwrap();
        assert_eq!(c, Config::default());
        assert_eq!(c.mixer.inputs.len(), MIXER_INPUTS);
    }

    #[test]
    fn patch_changes_one_field() {
        let mut v = serde_json::to_value(Config::default()).unwrap();
        merge_patch(&mut v, &json!({"clock": {"mode": "manual", "source": "pi"}}));
        let c: Config = serde_json::from_value(v).unwrap();
        assert_eq!(c.clock.mode, ClockMode::Manual);
        assert_eq!(c.clock.source, ClockSource::Pi);
        assert_eq!(c.clock.hold_s, 10);
    }

    #[test]
    fn sanitize_fixes_bad_values() {
        let mut c = Config::default();
        c.audio.taps = 7;
        c.mixer.inputs.truncate(1);
        c.mixer.master_db = 99.0;
        c.spotify.name = "bad name!".into();
        let notes = c.sanitize();
        assert_eq!(c.audio.taps, 32);
        assert_eq!(c.mixer.inputs.len(), MIXER_INPUTS);
        assert_eq!(c.mixer.master_db, MAX_DB);
        assert_eq!(c.spotify.name, "Spotify");
        assert!(notes.len() >= 2);
    }

    #[test]
    fn device_names() {
        assert!(valid_device_name("X32"));
        assert!(valid_device_name("BT-Whiteouts-S24"));
        assert!(!valid_device_name("-x"));
        assert!(!valid_device_name("a b"));
        assert!(!valid_device_name(&"a".repeat(32)));
    }
}
