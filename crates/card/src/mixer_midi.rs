//! A USB MIDI controller for the mixer (for example a Korg nanoKONTROL Studio): faders and
//! knobs set levels, buttons toggle mutes.
//!
//! Controls are learned: pick a target in the web app, then move the control. A fader picks up
//! the level only when it reaches the current one (soft takeover), so a level set elsewhere does
//! not jump. Mute buttons get their LED set to the mute state, for controllers that take it.
//! Moves are saved through the agent, like moves in the web app.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use alsa::rawmidi::Rawmidi;
use alsa::Direction;
use anyhow::{anyhow, bail, Result};
use dc_proto::agent::{Request, AGENT_SOCKET};
use dc_proto::config::{mixer_target, MidiAction, MidiKind, MidiMap, MixTarget, MixerMidi, MIN_DB};
use log::{info, warn};
use serde_json::{json, Value};

use crate::cards;
use crate::midi::{read_ready, StreamParser};
use crate::mixer::MixerControl;

const SAVE_EVERY: Duration = Duration::from_millis(500);
const REOPEN_EVERY: Duration = Duration::from_secs(2);
/// Cards that are never the controller ("auto").
const NOT_CONTROLLERS: &[&str] = &["XUSB", "Loopback"];
/// How near (as a fader position) a fader must come to the current level to take it over.
const PICKUP: f64 = 3.0 / 127.0;
/// Fader position change for one step of an endless knob (about 100 steps bottom to top).
const KNOB_STEP: f64 = 0.01;

/// Endless knobs (Mackie V-Pots, many controllers' "relative" mode) send a step count with a
/// sign bit: 1-15 is clockwise, 65-79 counter-clockwise.
fn knob_steps(v: u8) -> Option<f64> {
    match v {
        1..=15 => Some(f64::from(v)),
        65..=79 => Some(-f64::from(v - 64)),
        _ => None,
    }
}

/// Fader position (0..1) to dB: the X32 law, scaled so the top is `top_db`.
fn fader_to_db(p: f64, top_db: f64) -> f64 {
    pos_to_db(p.clamp(0.0, 1.0) * db_to_pos(top_db))
}

/// dB to fader position; above the top is 1.
fn db_to_fader(db: f64, top_db: f64) -> f64 {
    let top = db_to_pos(top_db);
    if top <= 0.0 {
        1.0
    } else {
        (db_to_pos(db) / top).min(1.0)
    }
}

/// X32 fader law: position 0..1 to dB (bottom = off).
pub fn pos_to_db(p: f64) -> f64 {
    let p = p.clamp(0.0, 1.0);
    if p <= 0.0 {
        MIN_DB
    } else if p < 0.0625 {
        -90.0 + p / 0.0625 * 30.0
    } else if p < 0.25 {
        -60.0 + (p - 0.0625) / 0.1875 * 30.0
    } else if p < 0.5 {
        -30.0 + (p - 0.25) / 0.25 * 20.0
    } else {
        -10.0 + (p - 0.5) / 0.5 * 20.0
    }
}

pub fn db_to_pos(db: f64) -> f64 {
    if db <= MIN_DB {
        0.0
    } else if db < -60.0 {
        (db + 90.0) / 30.0 * 0.0625
    } else if db < -30.0 {
        0.0625 + (db + 60.0) / 30.0 * 0.1875
    } else if db < -10.0 {
        0.25 + (db + 30.0) / 20.0 * 0.25
    } else {
        (0.5 + (db + 10.0) / 20.0 * 0.5).min(1.0)
    }
}

/// One control message: what moved, its position 0..1, and whether it is a press.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Ctl {
    kind: MidiKind,
    ch: u8,
    num: u8,
    pos: f64,
    pressed: bool,
    /// The 7-bit value (0 for pitch bend).
    raw: u8,
}

/// Note-off is a note at 0; pitch bend (Mackie faders) is 14-bit.
fn decode(m: &[u8]) -> Option<Ctl> {
    let (status, ch) = (m.first()? & 0xf0, m[0] & 0x0f);
    let seven = |kind, num: u8, v: u8| Ctl { kind, ch, num, pos: f64::from(v) / 127.0, pressed: v > 0, raw: v };
    match (status, m.len()) {
        (0xb0, 3) => Some(seven(MidiKind::Cc, m[1], m[2])),
        (0x90, 3) => Some(seven(MidiKind::Note, m[1], m[2])),
        (0x80, 3) => Some(seven(MidiKind::Note, m[1], 0)),
        (0xe0, 3) => {
            let v = u16::from(m[1]) | u16::from(m[2]) << 7;
            Some(Ctl { kind: MidiKind::Pb, ch, num: 0, pos: f64::from(v) / 16383.0, pressed: v > 0, raw: 0 })
        }
        _ => None,
    }
}

fn describe(kind: MidiKind, ch: u8, num: u8) -> String {
    match kind {
        MidiKind::Cc => format!("CC {num} (ch {})", ch + 1),
        MidiKind::Note => format!("note {num} (ch {})", ch + 1),
        MidiKind::Pb => format!("pitch bend (ch {})", ch + 1),
    }
}

fn hex(m: &[u8]) -> String {
    m.iter().map(|b| format!("{b:02X}")).collect::<Vec<_>>().join(" ")
}

fn target_name(t: &str) -> String {
    match mixer_target(t) {
        Some(MixTarget::Master) => "Master".into(),
        Some(MixTarget::Output(o)) => format!("Out {o}"),
        _ => format!("Input {t}"),
    }
}

/// What a mapping does, for people.
fn what_it_does(action: MidiAction, target: &str, preset: Option<&str>) -> String {
    let preset = preset.unwrap_or("?");
    match action {
        MidiAction::Gain => format!("{} level", target_name(target)),
        MidiAction::Mute => format!("{} mute", target_name(target)),
        MidiAction::RoutePreset => format!("routing preset \"{preset}\""),
        MidiAction::MixPreset => format!("mix preset \"{preset}\""),
    }
}

/// (target, action, preset) of a mapping being learned.
type Learning = (String, MidiAction, Option<String>);

#[derive(Default)]
struct Pickup {
    picked: bool,
    last_pos: Option<f64>,
    /// Level this fader last set; a different level means it was moved elsewhere.
    last_db: Option<f64>,
}

#[derive(Default)]
struct State {
    device: Option<String>,
    name: Option<String>,
    error: Option<String>,
    last: Option<String>,
    learned: Option<String>,
    /// The last routing-preset press, for the web container: {seq, name}.
    event: Option<Value>,
}

/// Agent calls, run off the MIDI thread so a slow agent never holds up the controls.
type Job = Box<dyn FnOnce() + Send>;

pub struct MidiControl {
    mixer: Arc<MixerControl>,
    jobs: Mutex<Sender<Job>>,
    cfg: Mutex<MixerMidi>,
    /// The console's card, never used as the controller.
    console: Mutex<String>,
    learn: Mutex<Option<Learning>>,
    state: Arc<Mutex<State>>,
}

impl MidiControl {
    pub fn start(mixer: Arc<MixerControl>, running: Arc<AtomicBool>) -> Result<Arc<Self>> {
        let (tx, rx) = channel::<Job>();
        std::thread::Builder::new().name("mixer-midi-save".into()).spawn(move || {
            for job in rx {
                job();
            }
        })?;
        let me = Arc::new(Self {
            mixer,
            jobs: Mutex::new(tx),
            cfg: Mutex::new(MixerMidi::default()),
            console: Mutex::default(),
            learn: Mutex::default(),
            state: Arc::default(),
        });
        let m = me.clone();
        std::thread::Builder::new().name("mixer-midi".into()).spawn(move || m.run(&running))?;
        Ok(me)
    }

    fn background(&self, job: impl FnOnce() + Send + 'static) {
        let _ = self.jobs.lock().unwrap().send(Box::new(job));
    }

    pub fn configure(&self, cfg: &MixerMidi, console: &str) {
        *self.cfg.lock().unwrap() = cfg.clone();
        *self.console.lock().unwrap() = console.to_owned();
    }

    /// Learn the next control for a target or preset, or cancel (neither given).
    pub fn learn(&self, target: Option<String>, action: Option<MidiAction>, preset: Option<String>) -> Result<Value> {
        let preset = preset.map(|p| p.trim().to_owned()).filter(|p| !p.is_empty());
        let new = match (action, target, preset) {
            (Some(a @ (MidiAction::RoutePreset | MidiAction::MixPreset)), _, Some(p)) => Some((String::new(), a, Some(p))),
            (Some(MidiAction::RoutePreset | MidiAction::MixPreset), _, None) => bail!("which preset?"),
            (a, Some(t), _) => {
                mixer_target(&t).ok_or_else(|| anyhow!("no mixer target {t} (1-8, master or out1-out4)"))?;
                Some((t, a.unwrap_or(MidiAction::Gain), None))
            }
            (_, None, _) => None,
        };
        // One lock at a time: status() takes them again.
        *self.learn.lock().unwrap() = new;
        self.state.lock().unwrap().learned = None;
        Ok(self.status())
    }

    pub fn status(&self) -> Value {
        let learning = self.learn.lock().unwrap().clone().map(|(t, a, p)| json!({ "target": t, "action": a, "preset": p }));
        let st = self.state.lock().unwrap();
        let cfg = self.cfg.lock().unwrap();
        json!({
            "enabled": cfg.enabled,
            "device": st.device,
            "name": st.name,
            "error": st.error,
            "last": st.last,
            "learning": learning,
            "learned": st.learned,
            "event": st.event,
            "map": cfg.map,
        })
    }

    /// The controller's card: as set, or the first MIDI card that is not the console.
    fn find(&self, cfg: &MixerMidi) -> Result<(String, String), String> {
        if cfg.device != "auto" {
            return match cards::find(&cfg.device) {
                None => Err(format!("{} is not connected", cfg.device)),
                Some(c) if !c.midi => Err(format!("{} (hw:{}) has no MIDI port", c.name, c.id)),
                Some(c) => Ok((format!("hw:{},0", c.index), c.name)),
            };
        }
        let console = cards::find(&self.console.lock().unwrap()).map(|c| c.index);
        cards::list()
            .into_iter()
            .find(|c| c.midi && Some(c.index) != console && !NOT_CONTROLLERS.contains(&c.id.as_str()))
            .map(|c| (format!("hw:{},0", c.index), c.name))
            .ok_or_else(|| "no MIDI controller plugged in".to_owned())
    }

    fn run(&self, running: &AtomicBool) {
        let mut port: Option<(Rawmidi, Option<Rawmidi>)> = None;
        let mut retry_at = Instant::now();
        let mut parser = StreamParser::default();
        let mut buf = [0u8; 512];
        let mut msgs: Vec<Vec<u8>> = Vec::new();
        let mut pickup: HashMap<String, Pickup> = HashMap::new();
        let mut dirty: HashSet<MixTarget> = HashSet::new();
        let mut last_raw: HashMap<(MidiKind, u8, u8), u8> = HashMap::new();
        let mut leds: HashMap<(MidiKind, u8, u8), bool> = HashMap::new();
        let mut next_save = Instant::now() + SAVE_EVERY;
        while running.load(Ordering::Relaxed) {
            let cfg = self.cfg.lock().unwrap().clone();
            if !cfg.enabled && port.take().is_some() {
                info!("mixer MIDI: off");
                *self.state.lock().unwrap() = State::default();
            }
            if cfg.enabled && port.is_none() && Instant::now() >= retry_at {
                retry_at = Instant::now() + REOPEN_EVERY;
                match self.find(&cfg).and_then(|(dev, name)| {
                    let inp = Rawmidi::new(&dev, Direction::Capture, true).map_err(|e| format!("cannot open {dev}: {e}"))?;
                    Ok((inp, Rawmidi::new(&dev, Direction::Playback, true).ok(), dev, name))
                }) {
                    Ok((inp, out, dev, name)) => {
                        info!("mixer MIDI: {name} ({dev})");
                        let mut st = self.state.lock().unwrap();
                        (st.device, st.name, st.error) = (Some(dev), Some(name), None);
                        parser = StreamParser::default();
                        last_raw.clear();
                        leds.clear();
                        pickup.clear();
                        port = Some((inp, out));
                    }
                    Err(e) => {
                        let mut st = self.state.lock().unwrap();
                        if st.error.as_ref() != Some(&e) {
                            if st.device.is_some() {
                                warn!("mixer MIDI: {e}");
                            }
                            (st.device, st.name, st.error) = (None, None, Some(e));
                        }
                    }
                }
            }
            match &port {
                Some((inp, out)) => {
                    msgs.clear();
                    if let Err(e) = read_ready(inp, &mut buf, &mut parser, &mut msgs) {
                        warn!("mixer MIDI: {e}");
                        self.state.lock().unwrap().error = Some(e);
                        port = None;
                        continue;
                    }
                    for m in &msgs {
                        match decode(m) {
                            Some(c) => {
                                // A controller never sends the same position twice in a row; an
                                // endless knob sends the same step again and again.
                                let repeat = c.kind == MidiKind::Cc && last_raw.insert((c.kind, c.ch, c.num), c.raw) == Some(c.raw);
                                self.handle(&cfg, c, repeat, &mut pickup, &mut dirty);
                            }
                            // Clock and active sensing are not worth showing.
                            None if m[0] < 0xf8 => self.state.lock().unwrap().last = Some(format!("other: {}", hex(m))),
                            None => {}
                        }
                    }
                    if let Some(out) = out {
                        self.update_leds(&cfg, out, &mut leds);
                    }
                }
                None => std::thread::sleep(Duration::from_millis(200)),
            }
            if Instant::now() >= next_save {
                next_save = Instant::now() + SAVE_EVERY;
                let notes: Vec<Request> = dirty
                    .drain()
                    .filter_map(|t| {
                        let (g, m) = self.mixer.get(t)?;
                        let (input, output) = t.fields();
                        Some(Request::MixerNote { input, output, gain_db: Some(g), mute: Some(m) })
                    })
                    .collect();
                if !notes.is_empty() {
                    self.background(move || {
                        for req in notes {
                            if let Err(e) = dc_proto::agent::call(AGENT_SOCKET, &req, Duration::from_secs(2)) {
                                warn!("mixer MIDI: cannot save the level ({e})");
                            }
                        }
                    });
                }
            }
        }
    }

    fn handle(&self, cfg: &MixerMidi, c: Ctl, repeat: bool, pickup: &mut HashMap<String, Pickup>, dirty: &mut HashSet<MixTarget>) {
        let Ctl { kind, ch, num, pos, pressed, raw } = c;
        let what = describe(kind, ch, num);
        self.state.lock().unwrap().last = Some(format!("{what} = {:.0}%", pos * 100.0));

        let learning = self.learn.lock().unwrap().clone();
        if let Some((target, action, preset)) = learning {
            // Faders and knobs send controllers; for a button, take the press.
            let fits = match action {
                MidiAction::Gain => kind != MidiKind::Note,
                _ => kind != MidiKind::Pb && pressed,
            };
            if !fits {
                return;
            }
            let mut map = cfg.map.clone();
            map.retain(|e| {
                !(e.target == target && e.action == action && e.preset == preset) && !(e.kind == kind && e.channel == ch && e.number == num)
            });
            map.push(MidiMap { target: target.clone(), action, kind, channel: ch, number: num, preset: preset.clone(), relative: false });
            let label = format!("{what} → {}", what_it_does(action, &target, preset.as_deref()));
            info!("mixer MIDI: learned {label}");
            *self.learn.lock().unwrap() = None;
            self.cfg.lock().unwrap().map = map.clone();
            pickup.remove(&target);
            self.state.lock().unwrap().learned = Some(label.clone());
            let state = self.state.clone();
            self.background(move || {
                let req = Request::Patch { patch: json!({ "mixer_midi": { "map": map } }) };
                let err = match dc_proto::agent::call(AGENT_SOCKET, &req, Duration::from_secs(3)) {
                    Ok(r) if r.ok => return,
                    Ok(r) => r.error.unwrap_or_default(),
                    Err(e) => e.to_string(),
                };
                warn!("mixer MIDI: {label} not saved: {err}");
                state.lock().unwrap().learned = Some(format!("{label} (not saved: {err})"));
            });
            return;
        }

        let mut found_knob = false;
        for e in cfg.map.iter().filter(|e| e.kind == kind && e.channel == ch && e.number == num) {
            if matches!(e.action, MidiAction::RoutePreset | MidiAction::MixPreset) {
                if pressed {
                    self.recall(e);
                }
                continue;
            }
            let Some(input) = mixer_target(&e.target) else { continue };
            let Some((gain, mute)) = self.mixer.get(input) else { continue };
            match e.action {
                MidiAction::Gain if e.relative || (repeat && knob_steps(raw).is_some()) => {
                    found_knob |= !e.relative;
                    let Some(steps) = knob_steps(raw) else { continue };
                    let top = cfg.fader_top_db;
                    let db = fader_to_db(db_to_fader(gain, top) + steps * KNOB_STEP, top);
                    // Above the fader's top (set elsewhere): only turning down moves it.
                    if (steps > 0.0 && db > gain) || (steps < 0.0 && db < gain) {
                        if self.mixer.set(input, Some(db), None).is_ok() {
                            dirty.insert(input);
                        }
                    }
                }
                MidiAction::Gain => {
                    let db = fader_to_db(pos, cfg.fader_top_db);
                    let p = pickup.entry(e.target.clone()).or_default();
                    if p.last_db.is_some_and(|l| (l - gain).abs() > 0.05) {
                        p.picked = false;
                    }
                    if !p.picked {
                        // A level above the top is taken over at the top.
                        let cur = db_to_fader(gain, cfg.fader_top_db);
                        let crossed = p.last_pos.is_some_and(|l| (l - cur).signum() != (pos - cur).signum());
                        p.picked = (pos - cur).abs() <= PICKUP || crossed;
                    }
                    p.last_pos = Some(pos);
                    if p.picked && self.mixer.set(input, Some(db), None).is_ok() {
                        p.last_db = self.mixer.get(input).map(|(g, _)| g);
                        dirty.insert(input);
                    }
                }
                MidiAction::Mute => {
                    if pressed && self.mixer.set(input, None, Some(!mute)).is_ok() {
                        dirty.insert(input);
                    }
                }
                MidiAction::RoutePreset | MidiAction::MixPreset => {}
            }
        }
        if found_knob {
            self.mark_knob(kind, ch, num);
        }
    }

    /// Remembers that a learned control is an endless knob.
    fn mark_knob(&self, kind: MidiKind, ch: u8, num: u8) {
        let map = {
            let mut cfg = self.cfg.lock().unwrap();
            for e in cfg.map.iter_mut().filter(|e| e.kind == kind && e.channel == ch && e.number == num && e.action == MidiAction::Gain) {
                e.relative = true;
            }
            cfg.map.clone()
        };
        info!("mixer MIDI: {} is an endless knob", describe(kind, ch, num));
        self.background(move || {
            let req = Request::Patch { patch: json!({ "mixer_midi": { "map": map } }) };
            match dc_proto::agent::call(AGENT_SOCKET, &req, Duration::from_secs(3)) {
                Ok(r) if r.ok => {}
                Ok(r) => warn!("mixer MIDI: knob not saved: {}", r.error.unwrap_or_default()),
                Err(e) => warn!("mixer MIDI: knob not saved: {e}"),
            }
        });
    }

    /// A preset button. Mix presets go to the agent; routing presets to the web container, which
    /// polls the event (the time in ms keeps it increasing across restarts).
    fn recall(&self, e: &MidiMap) {
        let Some(name) = e.preset.clone() else { return };
        if e.action == MidiAction::RoutePreset {
            info!("mixer MIDI: routing preset \"{name}\"");
            self.state.lock().unwrap().event = Some(json!({ "seq": dc_core::status::now_ms(), "kind": "route_preset", "name": name }));
            return;
        }
        self.background(move || {
            let req = Request::MixPresetRecall { name: name.clone() };
            match dc_proto::agent::call(AGENT_SOCKET, &req, Duration::from_secs(5)) {
                Ok(r) if r.ok => info!("mixer MIDI: mix preset \"{name}\""),
                Ok(r) => warn!("mixer MIDI: mix preset \"{name}\": {}", r.error.unwrap_or_default()),
                Err(e) => warn!("mixer MIDI: mix preset \"{name}\": {e}"),
            }
        });
    }

    /// Lights mute buttons that are muted (for controllers whose LEDs the host may set).
    fn update_leds(&self, cfg: &MixerMidi, out: &Rawmidi, leds: &mut HashMap<(MidiKind, u8, u8), bool>) {
        use std::io::Write;
        for e in cfg.map.iter().filter(|e| e.action == MidiAction::Mute && e.kind != MidiKind::Pb) {
            let Some(input) = mixer_target(&e.target) else { continue };
            let Some((_, mute)) = self.mixer.get(input) else { continue };
            let key = (e.kind, e.channel, e.number);
            if leds.get(&key) == Some(&mute) {
                continue;
            }
            let status = if e.kind == MidiKind::Cc { 0xb0 } else { 0x90 };
            if out.io().write_all(&[status | e.channel, e.number, if mute { 127 } else { 0 }]).is_ok() {
                leds.insert(key, mute);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fader_law_round_trips() {
        assert_eq!(pos_to_db(0.0), MIN_DB);
        assert!((pos_to_db(0.75) - 0.0).abs() < 1e-9);
        assert!((pos_to_db(1.0) - 10.0).abs() < 1e-9);
        for v in 1..=127 {
            let p = f64::from(v) / 127.0;
            assert!((db_to_pos(pos_to_db(p)) - p).abs() < 1e-9, "{v}");
        }
        assert_eq!(db_to_pos(12.0), 1.0);
        // Top at 0 dB: the fader's top is 0 dB, its middle is lower than with the X32 law.
        assert!(fader_to_db(1.0, 0.0).abs() < 1e-9);
        assert!((fader_to_db(1.0, 10.0) - 10.0).abs() < 1e-9);
        assert!(fader_to_db(0.5, 0.0) < pos_to_db(0.5));
        assert_eq!(fader_to_db(0.0, 0.0), MIN_DB);
        assert_eq!(db_to_fader(6.0, 0.0), 1.0);
        for v in 1..=127 {
            let p = f64::from(v) / 127.0;
            assert!((db_to_fader(fader_to_db(p, -10.0), -10.0) - p).abs() < 1e-9, "{v}");
        }
    }

    #[test]
    fn decodes_controls() {
        let c = decode(&[0xb2, 13, 127]).unwrap();
        assert_eq!((c.kind, c.ch, c.num, c.pos, c.pressed), (MidiKind::Cc, 2, 13, 1.0, true));
        let n = decode(&[0x80, 40, 100]).unwrap();
        assert_eq!((n.kind, n.pressed), (MidiKind::Note, false));
        let pb = decode(&[0xe1, 0x7f, 0x7f]).unwrap();
        assert_eq!((pb.kind, pb.ch, pb.pos), (MidiKind::Pb, 1, 1.0));
        assert_eq!(decode(&[0xe0, 0, 0x40]).unwrap().pos, 8192.0 / 16383.0);
        assert_eq!(decode(&[0xf8]), None);
    }

    #[test]
    fn knob_steps_have_a_sign_bit() {
        assert_eq!(knob_steps(1), Some(1.0));
        assert_eq!(knob_steps(65), Some(-1.0));
        assert_eq!(knob_steps(67), Some(-3.0));
        assert_eq!(knob_steps(0), None);
        assert_eq!(knob_steps(64), None);
        assert_eq!(knob_steps(100), None);
    }
}
