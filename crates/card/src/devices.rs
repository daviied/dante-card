//! The extra Dante devices, run by `dante-card devices` (dante-card-devices.service):
//! "USB-Audio" (a USB audio card, both ways), "Spotify" (Soloist, through PipeWire into an ALSA
//! loopback card), "Mixer" (8 stereo inputs to a stereo mix) and one device per paired
//! Bluetooth phone or speaker ([`crate::bluetooth`]).
//!
//! Each is its own Inferno device on the Pi's IP address (own name, process ID and ports). A
//! thread per direction moves audio between Inferno's ring and an ALSA PCM, resampling between
//! the PTP media clock and the device's own clock with [`RxPath`] / [`TxPath`]. The service
//! follows the settings file live; a device whose hardware is away stays on Dante (silent).
//! The agent talks to [`DEVICES_SOCKET`] for Bluetooth and live mixer changes.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixListener;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use alsa::mixer::{Mixer as AlsaMixer, Selem};
use anyhow::{anyhow, bail, Result};
use dc_core::inferno::{DanteConfig, Inferno, PID_MIXER, PID_SPOTIFY, PID_USB_AUDIO};
use dc_core::media::MediaTime;
use dc_core::monitor::{gain_of, AtomicF64, PathMonitor, Peaks};
use dc_core::paths::{RxPath, Tuning, TxPath};
use dc_core::pcm::{pick_rate, UsbConfig, UsbStream};
use dc_core::ring::SharedRing;
use dc_proto::agent::{Request, Response, DEVICES_SOCKET, MAX_LINE};
use dc_proto::config::{Config, CONFIG_PATH};
use log::{info, warn};
use serde_json::{json, Value};

use crate::bluetooth::Bluetooth;
use crate::bridge::DANTE_MAX_FRAMES_PER_PACKET;
use crate::mixer::{self, MixerControl};
use crate::{cards, settings};

/// Two-channel devices cost little, so the resampler stays at full quality.
const TAPS: usize = 32;
/// At or below this level a device is silent.
pub const MUTE_DB: f64 = -60.0;
/// Bluetooth clocks are tracked slowly: the audio comes in bursts.
const BT_LOOP_BW_HZ: f64 = 0.02;
const BT_ERROR_AVG_S: f64 = 2.0;
const RT_PRIORITY: u8 = 70;
/// Spotify's loopback card (snd-aloop, id Loopback): PipeWire plays into device 0, we capture
/// from device 1.
pub const SPOTIFY_PCM: &str = "hw:Loopback,1,0";
/// Spotify's audio is written this far ahead of the Dante transmitter: room for a 4 ms CPU
/// stall, and latency does not matter for it.
const SPOTIFY_LEAD_MS: f64 = 10.0;

/// The ALSA side of one direction. A change reopens it (without touching Dante).
#[derive(Clone, Debug)]
pub struct Endpoint {
    /// ALSA PCM name, or for a USB card a `hw:`/`port:` spec resolved at each open.
    pub pcm: String,
    /// A USB sound card: checked for presence and asked for its rates first.
    pub usb_card: bool,
    /// Bluetooth: whether the device is connected (opening is not tried while it is not).
    pub gate: Option<Arc<AtomicBool>>,
    pub period: usize,
    pub periods: u32,
    /// Inputs: how far ahead of the Dante transmitter's reading we write, for bursty sources.
    pub lead_ms: f64,
    /// Audio comes in bursts (Bluetooth): the drift loop is slow and averaged.
    pub bursty: bool,
}

impl PartialEq for Endpoint {
    fn eq(&self, o: &Self) -> bool {
        (&self.pcm, self.usb_card, self.period, self.periods, self.lead_ms.to_bits(), self.bursty)
            == (&o.pcm, o.usb_card, o.period, o.periods, o.lead_ms.to_bits(), o.bursty)
    }
}

#[derive(Clone, Debug)]
pub struct Spec {
    /// Stable key: "usb", "spotify", "mixer", "bt:AA:BB:...".
    pub key: String,
    /// What it is, for the web UI.
    pub label: String,
    /// "usb_audio", "spotify", "mixer", "bt_source", "bt_destination".
    pub kind: &'static str,
    /// A change restarts the Dante device.
    pub dante: DanteConfig,
    /// Dante -> ALSA playback.
    pub output: Option<Endpoint>,
    /// ALSA capture -> Dante.
    pub input: Option<Endpoint>,
    /// Mixes its receive channels into its transmit channels instead of using ALSA.
    pub mixer: bool,
    pub level_db: f64,
}

/// Dante latency at least for devices where a few ms more cost nothing (Bluetooth adds 100 ms
/// and more, Spotify and the mixer are not live paths). The Pi's CPUs now and then stall for
/// ~4 ms; with 1 ms each stall is a dropout on these devices' Dante streams.
pub const RELAXED_LATENCY_NS: u32 = 10_000_000;

/// [`dante_config`] with at least [`RELAXED_LATENCY_NS`].
pub fn relaxed_dante_config(cfg: &Config, name: &str, model: &str, process_id: u16, rx: usize, tx: usize) -> DanteConfig {
    let mut d = dante_config(cfg, name, model, process_id, rx, tx);
    d.latency_ns = d.latency_ns.max(RELAXED_LATENCY_NS);
    d
}

/// A Dante device's settings from the shared audio settings.
pub fn dante_config(cfg: &Config, name: &str, model: &str, process_id: u16, rx: usize, tx: usize) -> DanteConfig {
    DanteConfig {
        name: name.to_owned(),
        model: model.to_owned(),
        bind: cfg.network.interface.clone(),
        sample_rate: cfg.audio.sample_rate,
        rx_channels: rx,
        tx_channels: tx,
        latency_ns: cfg.audio.latency_us.saturating_mul(1000),
        process_id,
    }
}

fn usb_spec(cfg: &Config) -> Option<Spec> {
    let u = &cfg.usb_audio;
    if !u.enabled {
        return None;
    }
    let ep = Endpoint { pcm: u.device.clone(), usb_card: true, gate: None, period: 64, periods: 3, lead_ms: 0.0, bursty: false };
    // USB capture arrives in bursts of several 1 ms packets: a 4 ms buffer overran every few
    // seconds on a C-Media card. Recording latency matters less than playback latency.
    let input = Endpoint { period: 128, periods: 4, ..ep.clone() };
    Some(Spec {
        key: "usb".into(),
        label: "USB audio card".into(),
        kind: "usb_audio",
        dante: dante_config(cfg, &u.name, "USB audio card", PID_USB_AUDIO, u.channels, u.channels),
        output: Some(ep),
        input: Some(input),
        mixer: false,
        level_db: 0.0,
    })
}

fn spotify_spec(cfg: &Config) -> Option<Spec> {
    let s = &cfg.spotify;
    s.enabled.then(|| Spec {
        key: "spotify".into(),
        label: "Spotify".into(),
        kind: "spotify",
        dante: relaxed_dante_config(cfg, &s.name, "Spotify", PID_SPOTIFY, 0, 2),
        output: None,
        input: Some(Endpoint { pcm: SPOTIFY_PCM.into(), usb_card: false, gate: None, period: 256, periods: 4, lead_ms: SPOTIFY_LEAD_MS, bursty: false }),
        mixer: false,
        level_db: 0.0,
    })
}

fn mixer_spec(cfg: &Config) -> Option<Spec> {
    let m = &cfg.mixer;
    m.enabled.then(|| Spec {
        key: "mixer".into(),
        label: "Mixer".into(),
        kind: "mixer",
        dante: relaxed_dante_config(cfg, &m.name, "8-input mixer", PID_MIXER, mixer::INPUT_CHANNELS, mixer::OUTPUT_CHANNELS),
        output: None,
        input: None,
        mixer: true,
        level_db: 0.0,
    })
}

#[derive(Clone)]
struct Report {
    state: &'static str,
    message: Option<String>,
    device: Option<String>,
    rate: u32,
    channels: usize,
    period: usize,
    latency_ms: f64,
}

impl Report {
    fn idle(state: &'static str, message: Option<String>) -> Self {
        Self { state, message, device: None, rate: 0, channels: 0, period: 0, latency_ms: 0.0 }
    }

    fn json(&self) -> Value {
        json!({
            "state": self.state,
            "message": self.message,
            "device": self.device,
            "rate": self.rate,
            "channels": self.channels,
            "period": self.period,
            "latency_ms": self.latency_ms,
        })
    }
}

/// One direction's live state.
struct Direction {
    report: Mutex<Report>,
    xruns: AtomicU64,
    peaks: Peaks,
    mon: Arc<PathMonitor>,
}

impl Direction {
    fn new() -> Self {
        Self { report: Mutex::new(Report::idle("starting", None)), xruns: AtomicU64::new(0), peaks: Peaks::new(2), mon: Arc::default() }
    }

    fn set(&self, r: Report) {
        *self.report.lock().unwrap() = r;
    }

    fn set_state(&self, state: &'static str) {
        self.report.lock().unwrap().state = state;
    }

    fn json(&self) -> Value {
        let mut v = self.report.lock().unwrap().json();
        v["xruns"] = self.xruns.load(Ordering::Relaxed).into();
        v["peak_db"] = json!(self.peaks.take_db());
        v["path"] = self.mon.snapshot();
        v
    }
}

/// Shared between the manager and one device's threads.
struct Shared {
    spec: Mutex<Spec>,
    /// Counts endpoint changes, which reopen the PCMs.
    generation: AtomicU64,
    gain: AtomicF64,
    dante: Mutex<&'static str>,
    out: Direction,
    inp: Direction,
    mixer: Arc<MixerControl>,
    stop: AtomicBool,
}

impl Shared {
    fn new(spec: &Spec, mixer: Arc<MixerControl>) -> Self {
        Self {
            spec: Mutex::new(spec.clone()),
            generation: AtomicU64::new(0),
            gain: AtomicF64::new(gain_of(spec.level_db, MUTE_DB)),
            dante: Mutex::new("starting"),
            out: Direction::new(),
            inp: Direction::new(),
            mixer,
            stop: AtomicBool::new(false),
        }
    }

    /// Takes new settings with the same Dante identity: the level applies at once, endpoint
    /// changes reopen the PCMs.
    fn configure(&self, new: &Spec) {
        self.gain.store(gain_of(new.level_db, MUTE_DB));
        let mut cur = self.spec.lock().unwrap();
        if new.output != cur.output || new.input != cur.input {
            self.generation.fetch_add(1, Ordering::Release);
        }
        *cur = new.clone();
    }

    fn stopped(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }

    fn status(&self) -> Value {
        let spec = self.spec.lock().unwrap().clone();
        let mut v = json!({
            "key": spec.key,
            "label": spec.label,
            "kind": spec.kind,
            "name": spec.dante.name,
            "rx_channels": spec.dante.rx_channels,
            "tx_channels": spec.dante.tx_channels,
            "level_db": spec.level_db,
            "dante": *self.dante.lock().unwrap(),
        });
        if spec.output.is_some() {
            v["output"] = self.out.json();
        }
        if spec.input.is_some() {
            v["input"] = self.inp.json();
        }
        if spec.mixer {
            v["mixer"] = self.mixer.status();
        }
        v
    }
}

struct Device {
    dante: DanteConfig,
    shared: Arc<Shared>,
    thread: JoinHandle<()>,
}

impl Device {
    fn start(spec: &Spec, bw: f64, mixer: Arc<MixerControl>) -> Result<Self> {
        let shared = Arc::new(Shared::new(spec, mixer));
        let s = shared.clone();
        let thread = std::thread::Builder::new().name(format!("dev-{}", spec.dante.process_id)).spawn(move || device_thread(&s, bw))?;
        Ok(Self { dante: spec.dante.clone(), shared, thread })
    }

    fn stop(self) {
        self.shared.stop.store(true, Ordering::Relaxed);
        let _ = self.thread.join();
    }
}

/// The service: keeps the running devices in line with the settings file and the paired
/// Bluetooth devices until `running` goes false.
pub fn run(running: Arc<AtomicBool>) -> Result<()> {
    dc_core::rt::lock_memory();
    let _ = std::fs::create_dir_all(dc_proto::agent::RUN_DIR);
    let bt = Bluetooth::start(running.clone());
    let mixer = Arc::new(MixerControl::new(&settings::load().mixer));
    let midi = crate::mixer_midi::MidiControl::start(mixer.clone(), running.clone())?;
    serve_control(bt.clone(), mixer.clone(), midi.clone())?;
    let mut devices: BTreeMap<String, Device> = BTreeMap::new();
    let mut last_error = String::new();
    let mut last_cfg: Option<Config> = None;
    let mut next_status = Instant::now();

    while running.load(Ordering::Relaxed) {
        match Config::load(CONFIG_PATH) {
            Ok(mut cfg) => {
                last_error.clear();
                cfg.sanitize();
                // Levels change live (web app, OSC, MIDI) and are saved behind them, so the
                // saved ones are taken only at start: a later save must not move a fader back.
                if last_cfg.as_ref().map(|c| &c.mixer) != Some(&cfg.mixer) {
                    if last_cfg.is_none() {
                        mixer.configure(&cfg.mixer);
                    } else {
                        mixer.set_labels(&cfg.mixer);
                    }
                }
                midi.configure(&cfg.mixer_midi, &cfg.bridge.device);
                bt.configure(&cfg);
                let mut want: Vec<Spec> = usb_spec(&cfg).into_iter().chain(spotify_spec(&cfg)).chain(mixer_spec(&cfg)).collect();
                if cfg.bluetooth.enabled {
                    want.extend(bt.specs(&cfg));
                }
                // The USB card is found again each time ("auto" follows what is plugged in).
                for s in want.iter_mut().filter(|s| s.key == "usb") {
                    let pcm = resolve_usb_audio(&cfg);
                    for ep in [&mut s.output, &mut s.input].into_iter().flatten() {
                        ep.pcm.clone_from(&pcm);
                    }
                }
                // Stop what is gone or has a new identity, then start or update the rest.
                let stale: Vec<String> =
                    devices.iter().filter(|(k, d)| !want.iter().any(|s| &&s.key == k && s.dante == d.dante)).map(|(k, _)| k.clone()).collect();
                for k in stale {
                    if let Some(d) = devices.remove(&k) {
                        info!("Dante device \"{}\" stopping", d.dante.name);
                        d.stop();
                    }
                }
                for spec in &want {
                    match devices.get(&spec.key) {
                        Some(d) => d.shared.configure(spec),
                        None => match Device::start(spec, cfg.audio.loop_bw_hz, mixer.clone()) {
                            Ok(d) => {
                                devices.insert(spec.key.clone(), d);
                            }
                            Err(e) => warn!("cannot start Dante device \"{}\": {e:#}", spec.dante.name),
                        },
                    }
                }
                last_cfg = Some(cfg);
            }
            Err(e) => {
                if e != last_error {
                    warn!("ignoring settings: {e}");
                    last_error = e;
                }
            }
        }

        if Instant::now() >= next_status {
            next_status = Instant::now() + Duration::from_secs(1);
            let v = json!({
                "devices": devices.values().map(|d| d.shared.status()).collect::<Vec<_>>(),
                "mixer_midi": midi.status(),
            });
            dc_core::status::write(&dc_proto::agent::status_path("devices"), v);
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    for (_, d) in std::mem::take(&mut devices) {
        d.stop();
    }
    let _ = std::fs::remove_file(dc_proto::agent::status_path("devices"));
    let _ = std::fs::remove_file(DEVICES_SOCKET);
    Ok(())
}

/// "auto": the first USB audio card that is not the console (empty if none).
fn resolve_usb_audio(cfg: &Config) -> String {
    let d = &cfg.usb_audio.device;
    if d != "auto" {
        return d.clone();
    }
    cards::auto_usb_audio(&cfg.bridge.device).map(|c| format!("hw:{}", c.id)).unwrap_or_default()
}

/// Requests from the agent: Bluetooth, and live mixer levels.
fn serve_control(bt: Arc<Bluetooth>, mixer: Arc<MixerControl>, midi: Arc<crate::mixer_midi::MidiControl>) -> Result<()> {
    let _ = std::fs::remove_file(DEVICES_SOCKET);
    let listener = UnixListener::bind(DEVICES_SOCKET).map_err(|e| anyhow!("cannot listen on {DEVICES_SOCKET}: {e}"))?;
    // Only root (the agent) talks to it.
    let _ = std::fs::set_permissions(DEVICES_SOCKET, std::os::unix::fs::PermissionsExt::from_mode(0o600));
    std::thread::Builder::new().name("control".into()).spawn(move || {
        for stream in listener.incoming().flatten() {
            let (bt, mixer, midi) = (bt.clone(), mixer.clone(), midi.clone());
            let _ = std::thread::Builder::new().name("control-conn".into()).spawn(move || {
                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                let mut line = String::new();
                let mut w = match stream.try_clone() {
                    Ok(w) => w,
                    Err(_) => return,
                };
                if BufReader::new(stream.take(MAX_LINE as u64)).read_line(&mut line).is_err() {
                    return;
                }
                let reply = match serde_json::from_str::<Request>(&line) {
                    Ok(Request::Mixer { input, output, gain_db, mute }) => match dc_proto::config::MixTarget::from_request(input, output)
                        .map_err(|e| anyhow!(e))
                        .and_then(|t| mixer.set(t, gain_db, mute))
                    {
                        Ok(()) => Response::ok(mixer.status()),
                        Err(e) => Response::err(format!("{e:#}")),
                    },
                    Ok(Request::MixerEq { output, band, gain_db, bands, on }) => match mixer.set_eq(output, band, gain_db, bands.as_deref(), on) {
                        Ok(()) => Response::ok(mixer.status()),
                        Err(e) => Response::err(format!("{e:#}")),
                    },
                    Ok(Request::MixerLearn { target, action, preset }) => match midi.learn(target, action, preset) {
                        Ok(v) => Response::ok(v),
                        Err(e) => Response::err(format!("{e:#}")),
                    },
                    Ok(req) => match bt.command(&req) {
                        Ok(v) => Response::ok(v),
                        Err(e) => Response::err(format!("{e:#}")),
                    },
                    Err(e) => Response::err(format!("bad request: {e}")),
                };
                let _ = w.write_all(format!("{}\n", serde_json::to_string(&reply).unwrap_or_default()).as_bytes());
            });
        }
    })?;
    Ok(())
}

fn sleep_unless_stopped(shared: &Shared, limit: Duration) {
    let until = Instant::now() + limit;
    while Instant::now() < until && !shared.stopped() {
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// One Dante device: Inferno, then its worker threads once the PTP clock is there.
fn device_thread(shared: &Arc<Shared>, bw: f64) {
    let spec = shared.spec.lock().unwrap().clone();
    let d = &spec.dante;
    let frames = settings::ring_frames(d.sample_rate);
    let rx_ring = (d.rx_channels > 0).then(|| SharedRing::new(frames, d.rx_channels));
    let tx_ring = (d.tx_channels > 0).then(|| SharedRing::new(frames, d.tx_channels));
    let workers = if spec.mixer { 1 } else { spec.output.is_some() as usize + spec.input.is_some() as usize };
    let (mut inferno, mut clocks) = loop {
        if shared.stopped() {
            return;
        }
        match Inferno::start(d, rx_ring.clone(), tx_ring.clone(), workers.max(1)) {
            Ok(x) => break x,
            Err(e) => {
                warn!("Dante device \"{}\": {e:#}", d.name);
                *shared.dante.lock().unwrap() = "failed";
                sleep_unless_stopped(shared, Duration::from_secs(5));
            }
        }
    };
    *shared.dante.lock().unwrap() = "waiting_for_clock";
    let mut medias: Vec<MediaTime> = clocks.drain(..).map(|c| MediaTime::new(c, d.sample_rate)).collect();
    let stop = || shared.stopped();
    if let Some(start) = inferno.wait_and_start(&mut medias[0], &stop, &d.name) {
        for m in medias.iter_mut().skip(1) {
            m.set_start(start);
        }
        *shared.dante.lock().unwrap() = "running";
        info!("Dante device \"{}\" running", d.name);
        let mut threads = Vec::new();
        if spec.mixer {
            let (s, mut media) = (shared.clone(), medias.remove(0));
            let (rx, tx, rate) = (rx_ring.clone().unwrap(), tx_ring.clone().unwrap(), d.sample_rate);
            threads.push(std::thread::spawn(move || {
                dc_core::rt::set_realtime(RT_PRIORITY);
                mixer::run(&s.mixer, &rx, &tx, &mut media, rate, &|| s.stopped());
            }));
        } else {
            if let (Some(_), Some(ring)) = (&spec.output, rx_ring.clone()) {
                let (s, mut media) = (shared.clone(), medias.remove(0));
                threads.push(std::thread::spawn(move || pcm_loop(&s, &ring, &mut media, bw, true)));
            }
            if let (Some(_), Some(ring)) = (&spec.input, tx_ring.clone()) {
                let (s, mut media) = (shared.clone(), medias.remove(0));
                threads.push(std::thread::spawn(move || pcm_loop(&s, &ring, &mut media, bw, false)));
            }
        }
        for t in threads {
            let _ = t.join();
        }
    }
    inferno.shutdown();
}

/// Opens the PCM of one direction and moves audio until the device stops, reopening after
/// errors and endpoint changes.
fn pcm_loop(shared: &Shared, ring: &Arc<SharedRing>, media: &mut MediaTime, bw: f64, output: bool) {
    let dir = if output { &shared.out } else { &shared.inp };
    let mut last_problem = String::new();
    let mut prio_set = false;
    while !shared.stopped() {
        let generation = shared.generation.load(Ordering::Acquire);
        let (ep, dante) = {
            let s = shared.spec.lock().unwrap();
            (if output { s.output.clone() } else { s.input.clone() }, s.dante.clone())
        };
        let Some(ep) = ep else { return };
        if !prio_set {
            dc_core::rt::set_realtime(RT_PRIORITY);
            prio_set = true;
        }
        let result = if output {
            Output::open(&ep, dir, ring, &dante, bw).map(|mut o| o.play(shared, media, generation))
        } else {
            Input::open(&ep, dir, ring, &dante, bw).map(|mut i| i.record(shared, media, generation))
        };
        let problem = match result {
            Ok(Ok(())) => {
                last_problem.clear();
                continue;
            }
            Ok(Err(e)) | Err(e) => e,
        };
        let text = format!("{problem:#}");
        if text != last_problem {
            // Bluetooth devices come and go all day; only USB problems are news.
            if ep.gate.is_none() {
                warn!("\"{}\": {text}", dante.name);
            } else {
                info!("\"{}\": {text}", dante.name);
            }
            last_problem = text.clone();
        }
        dir.set(Report::idle("unavailable", Some(text)));
        let until = Instant::now() + Duration::from_secs(2);
        while Instant::now() < until && !shared.stopped() && shared.generation.load(Ordering::Acquire) == generation {
            // A Bluetooth device that connects is picked up within 100 ms.
            if ep.gate.as_ref().is_some_and(|g| g.load(Ordering::Relaxed)) && last_problem.ends_with("not connected") {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    dir.set(Report::idle("off", None));
}

/// Cheap adapters come up with their output turned well down. The Dante level does the work,
/// so the hardware goes to full; microphone paths stay as they were.
fn raise_hardware_level(device: &str) -> alsa::Result<()> {
    let card = device.split(',').next().unwrap_or(device);
    let mixer = AlsaMixer::new(card, false)?;
    for elem in mixer.iter() {
        let Some(selem) = Selem::new(elem) else { continue };
        let name = selem.get_id().get_name().unwrap_or("").to_ascii_lowercase();
        if !selem.has_playback_volume() || ["mic", "line", "capture"].iter().any(|n| name.contains(n)) {
            continue;
        }
        let (_, max) = selem.get_playback_volume_range();
        selem.set_playback_volume_all(max)?;
        if selem.has_playback_switch() {
            selem.set_playback_switch_all(1)?;
        }
    }
    Ok(())
}

/// Opens the endpoint's PCM in one direction at the rate nearest Dante's.
fn open_pcm(ep: &Endpoint, dir: alsa::Direction, dante_rate: u32) -> Result<(UsbStream, String, u32)> {
    if ep.gate.as_ref().is_some_and(|g| !g.load(Ordering::Relaxed)) {
        bail!("not connected");
    }
    let device = if ep.usb_card {
        if ep.pcm.is_empty() {
            bail!("no USB audio card connected");
        }
        if !cards::present(&ep.pcm) {
            bail!("USB audio card {} is not connected", ep.pcm);
        }
        cards::resolve(&ep.pcm)?
    } else {
        ep.pcm.clone()
    };
    // A USB card is asked for its rates first. A Bluetooth stream takes one user at a time and
    // is still busy for a moment after a close, so it is opened once, at the nearest rate.
    let rate = if ep.usb_card { pick_rate(&device, None, dante_rate)? } else { dante_rate };
    let stream = UsbStream::open(&UsbConfig { device: &device, rate, period: ep.period, periods: ep.periods, nearest: !ep.usb_card }, dir)?;
    let rate = stream.rate();
    if rate != dante_rate {
        info!("{device} runs at {rate} Hz; converting to {dante_rate} Hz");
    }
    if ep.usb_card && dir == alsa::Direction::Playback {
        if let Err(e) = raise_hardware_level(&device) {
            info!("cannot set {device}'s hardware level ({e})");
        }
    }
    Ok((stream, device, rate))
}

/// A ramp across the block, so moving the level does not click.
fn apply_gain(samples: &mut [i32], ch: usize, gain: &mut f32, target: f32) {
    let frames = (samples.len() / ch.max(1)).max(1);
    let step = (target - *gain) / frames as f32;
    for frame in samples.chunks_exact_mut(ch.max(1)) {
        *gain += step;
        for s in frame {
            *s = (*s as f32 * *gain) as i32;
        }
    }
    *gain = target;
}

/// Dante -> device.
struct Output {
    stream: UsbStream,
    rx: RxPath,
    /// Measure the queue by the buffer's fill level. A Bluetooth stream's reported delay also
    /// holds the radio and speaker latency, which moves by 100 ms and more.
    by_fill: bool,
    tap_name: String,
}

impl Output {
    fn open(ep: &Endpoint, dir: &Direction, ring: &Arc<SharedRing>, d: &DanteConfig, bw: f64) -> Result<Self> {
        let (stream, device, rate) = open_pcm(ep, alsa::Direction::Playback, d.sample_rate)?;
        let n = stream.period();
        let dr = d.sample_rate as f64;
        let period_ref = n as f64 * dr / rate as f64;
        let tuning = Tuning {
            period: n,
            taps: TAPS,
            ref_rate: d.sample_rate,
            dev_rate: rate,
            loop_bw_hz: if ep.bursty { bw.min(BT_LOOP_BW_HZ) } else { bw },
            rx_margin: 0.0,
            tx_lead: 0.0,
            // Bluetooth takes audio in bursts, so only a large error means a real stall.
            resync_threshold: if ep.bursty { (dr / 4.0).max(4.0 * period_ref) } else { (dr / 100.0).max(4.0 * period_ref) },
        };
        let rx = RxPath::new(ring.clone(), stream.channels(), dir.mon.clone(), &tuning);
        let latency_ms = ((stream.buffer() + n) as f64 + TAPS as f64 / 2.0 * rate as f64 / dr) * 1000.0 / rate as f64;
        info!("\"{}\" playing on {device}: {rate} Hz, period {n}, {latency_ms:.1} ms after the Dante latency", d.name);
        dir.set(Report { state: "running", message: None, device: Some(device), rate, channels: stream.channels(), period: n, latency_ms });
        Ok(Self { stream, rx, by_fill: !ep.usb_card, tap_name: format!("{} out", d.name) })
    }

    /// Pre-filling the whole buffer reaches the start threshold, which starts playback.
    fn start(&mut self) -> Result<()> {
        self.stream.stop();
        self.stream.prepare()?;
        let (n, ch) = (self.stream.period(), self.stream.channels());
        let silence = vec![0i32; n * ch];
        let mut remaining = self.stream.buffer();
        while remaining > 0 {
            let k = remaining.min(n);
            self.stream.write(&silence[..k * ch])?;
            remaining -= k;
        }
        self.rx.unlock();
        Ok(())
    }

    /// Runs until the endpoint changes or the device stops (`Ok`), or the PCM is gone (`Err`).
    fn play(&mut self, shared: &Shared, media: &mut MediaTime, generation: u64) -> Result<()> {
        self.start()?;
        let (n, ch) = (self.stream.period(), self.stream.channels());
        let buffer = self.stream.buffer() as i64;
        let mut gain = shared.gain.load() as f32;
        while !shared.stopped() && shared.generation.load(Ordering::Acquire) == generation {
            let now = media.now_rel();
            let delay = if self.by_fill { self.stream.avail().map(|a| (buffer - a).max(0)).unwrap_or(buffer) } else { self.stream.delay().unwrap_or(buffer) } as f64;
            self.rx.process(now, delay, n);
            let out = &mut self.rx.out[..n * ch];
            apply_gain(out, ch, &mut gain, shared.gain.load() as f32);
            crate::tap::note(&self.tap_name, out);
            shared.out.peaks.note(out, ch);
            if let Err(e) = self.stream.write(out) {
                if e.errno() == libc::ENODEV {
                    bail!("the card is gone");
                }
                shared.out.xruns.fetch_add(1, Ordering::Relaxed);
                info!("playback: {e}, restarting it");
                self.start()?;
            }
        }
        Ok(())
    }
}

/// Device -> Dante.
struct Input {
    stream: UsbStream,
    tx: TxPath,
    buf: Vec<i32>,
    /// No audio for this long means the source stopped sending (a paused phone).
    idle_after_ms: u32,
    tap_name: String,
}

impl Input {
    fn open(ep: &Endpoint, dir: &Direction, ring: &Arc<SharedRing>, d: &DanteConfig, bw: f64) -> Result<Self> {
        let (stream, device, rate) = open_pcm(ep, alsa::Direction::Capture, d.sample_rate)?;
        let n = stream.period();
        let dr = d.sample_rate as f64;
        let period_ref = n as f64 * dr / rate as f64;
        let tuning = Tuning {
            period: n,
            taps: TAPS,
            loop_bw_hz: if ep.bursty { bw.min(BT_LOOP_BW_HZ) } else { bw },
            ref_rate: d.sample_rate,
            dev_rate: rate,
            rx_margin: 0.0,
            tx_lead: DANTE_MAX_FRAMES_PER_PACKET + ep.lead_ms * dr / 1000.0,
            resync_threshold: (dr / 4.0).max(4.0 * period_ref),
        };
        let mut tx = TxPath::new(ring.clone(), stream.channels(), dir.mon.clone(), &tuning);
        if ep.bursty {
            tx.smooth_error(BT_ERROR_AVG_S);
        }
        let ch = stream.channels();
        let latency_ms = ((stream.buffer() + n) as f64 / rate as f64 + ep.lead_ms / 1000.0) * 1000.0;
        info!("\"{}\" recording from {device}: {rate} Hz, period {n}", d.name);
        dir.set(Report { state: "idle", message: None, device: Some(device), rate, channels: ch, period: n, latency_ms });
        let idle_after_ms = ((4 * n) as f64 * 1000.0 / rate as f64).max(150.0) as u32;
        Ok(Self { buf: vec![0; n * ch], stream, tx, idle_after_ms, tap_name: format!("{} in", d.name) })
    }

    fn start(&mut self) -> Result<()> {
        self.stream.stop();
        self.stream.prepare()?;
        self.stream.start()?;
        Ok(())
    }

    /// Runs until the endpoint changes or the device stops (`Ok`), or the PCM is gone (`Err`).
    fn record(&mut self, shared: &Shared, media: &mut MediaTime, generation: u64) -> Result<()> {
        self.start()?;
        let ch = self.stream.channels();
        let mut gain = shared.gain.load() as f32;
        let mut idle = true;
        while !shared.stopped() && shared.generation.load(Ordering::Acquire) == generation {
            let ready = match self.stream.wait(self.idle_after_ms) {
                Ok(r) => r,
                Err(e) => {
                    if e.errno() == libc::ENODEV {
                        bail!("the card is gone");
                    }
                    shared.inp.xruns.fetch_add(1, Ordering::Relaxed);
                    info!("capture: {e}, restarting it");
                    self.start()?;
                    false
                }
            };
            if !ready {
                if !idle {
                    // Silence on Dante instead of the ring's old audio going round.
                    self.tx.unlock();
                    idle = true;
                    shared.inp.set_state("idle");
                }
                continue;
            }
            if let Err(e) = self.stream.read(&mut self.buf) {
                if e.errno() == libc::ENODEV {
                    bail!("the card is gone");
                }
                shared.inp.xruns.fetch_add(1, Ordering::Relaxed);
                info!("capture: {e}, restarting it");
                self.start()?;
                self.tx.unlock();
                continue;
            }
            if idle {
                idle = false;
                shared.inp.set_state("running");
            }
            apply_gain(&mut self.buf, ch, &mut gain, shared.gain.load() as f32);
            crate::tap::note(&self.tap_name, &self.buf);
            shared.inp.peaks.note(&self.buf, ch);
            let pending = self.stream.avail().unwrap_or(0).max(0) as f64;
            self.tx.process(media.now_rel(), &self.buf, pending);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn levels() {
        let mut s = vec![1000, -1000, 1000, -1000];
        let mut g = 1.0;
        apply_gain(&mut s, 2, &mut g, 1.0);
        assert_eq!(s, [1000, -1000, 1000, -1000]);
    }

    #[test]
    fn specs_follow_settings() {
        let mut c = Config::default();
        c.spotify.enabled = true;
        c.mixer.enabled = true;
        let u = usb_spec(&c).unwrap();
        assert_eq!((u.dante.rx_channels, u.dante.tx_channels), (2, 2));
        assert!(u.output.is_some() && u.input.is_some());
        let s = spotify_spec(&c).unwrap();
        assert_eq!((s.dante.rx_channels, s.dante.tx_channels, s.dante.process_id), (0, 2, PID_SPOTIFY));
        let m = mixer_spec(&c).unwrap();
        assert_eq!((m.dante.rx_channels, m.dante.tx_channels), (16, 8));
        // A latency change makes a new Dante identity (the device restarts).
        let mut c2 = c.clone();
        c2.audio.latency_us = 2000;
        assert_ne!(usb_spec(&c2).unwrap().dante, u.dante);
        c.usb_audio.enabled = false;
        assert!(usb_spec(&c).is_none());
    }
}
