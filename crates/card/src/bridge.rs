//! The X32 bridge, run by `dante-card bridge` (dante-card-bridge.service): a Dante device with
//! `bridge.channels` channels each way, bridged to the console's X-USB card.
//!
//! The Dante device stays on the network while the console is away (silent), so routes and
//! the mixer keep working with no board connected. One realtime thread, pinned to the isolated
//! core, is paced by the X-USB card: every period it reads the captured period (this read is
//! what blocks), resamples Dante audio onto the console's clock and writes it out, and resamples
//! the captured audio onto the media clock for the Dante transmitter.

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use alsa::Direction;
use anyhow::{anyhow, bail, Result};
use dc_core::inferno::{DanteConfig, Inferno, PID_BRIDGE};
use dc_core::media::MediaTime;
use dc_core::monitor::{AtomicF64, PathMonitor};
use dc_core::paths::{RxPath, Tuning, TxPath};
use dc_core::pcm::{pick_rate, UsbConfig, UsbStream};
use dc_core::ring::SharedRing;
use dc_proto::config::{Config, CONFIG_PATH};
use log::{info, warn};
use serde_json::{json, Value};

use crate::cards;
use crate::settings;

/// Largest packet Inferno advertises to receivers (FPP_MAX_ADVERTISED in inferno_aoip).
pub const DANTE_MAX_FRAMES_PER_PACKET: f64 = 32.0;
/// The isolated core (`isolcpus=3`) and the audio thread's priority.
const AUDIO_CORE: usize = 3;
const AUDIO_PRIORITY: u8 = 80;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
enum Console {
    Absent = 0,
    Opening = 1,
    Streaming = 2,
}

impl Console {
    fn from(v: u8) -> Self {
        match v {
            1 => Console::Opening,
            2 => Console::Streaming,
            _ => Console::Absent,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Console::Absent => "absent",
            Console::Opening => "opening",
            Console::Streaming => "streaming",
        }
    }
}

#[derive(Default)]
struct Monitor {
    console: AtomicU8,
    clock_ok: AtomicBool,
    xruns: AtomicU64,
    /// Longest time spent on one period, as a fraction of the period.
    dsp: AtomicF64,
    rx: Arc<PathMonitor>,
    tx: Arc<PathMonitor>,
    /// Card facts and the last problem, for the status file.
    info: Mutex<Value>,
}

impl Monitor {
    fn set_console(&self, c: Console) {
        self.console.store(c as u8, Ordering::Relaxed);
    }

    fn set_info(&self, v: Value) {
        *self.info.lock().unwrap() = v;
    }

    fn status(&self, cfg: &Config) -> Value {
        let console = Console::from(self.console.load(Ordering::Relaxed));
        json!({
            "name": cfg.bridge.name,
            "channels": cfg.bridge.channels,
            "console": console.as_str(),
            "clock_ok": self.clock_ok.load(Ordering::Relaxed),
            "xruns": self.xruns.load(Ordering::Relaxed),
            "dsp": self.dsp.take(),
            "dante_to_usb": self.rx.snapshot(),
            "usb_to_dante": self.tx.snapshot(),
            "card": self.info.lock().unwrap().clone(),
        })
    }
}

/// Settings whose change needs a new Dante device or new streams: the service restarts.
fn identity(c: &Config) -> Value {
    json!([c.network, c.audio, c.bridge])
}

pub fn run(running: Arc<AtomicBool>) -> Result<()> {
    let cfg = settings::load();
    dc_core::rt::lock_memory();
    let (rate, ch) = (cfg.audio.sample_rate, cfg.bridge.channels);
    let rx_ring = SharedRing::new(settings::ring_frames(rate), ch);
    let tx_ring = SharedRing::new(settings::ring_frames(rate), ch);
    let dante = DanteConfig {
        name: cfg.bridge.name.clone(),
        model: "X32 USB bridge".into(),
        bind: cfg.network.interface.clone(),
        sample_rate: rate,
        rx_channels: ch,
        tx_channels: ch,
        latency_ns: cfg.audio.latency_us.saturating_mul(1000),
        process_id: PID_BRIDGE,
    };
    let (mut inferno, mut clocks) = Inferno::start(&dante, Some(rx_ring.clone()), Some(tx_ring.clone()), 1)?;
    let mon = Arc::new(Monitor::default());

    // Status and settings: a changed identity restarts the service (systemd starts it again).
    let status = {
        let (mon, running) = (mon.clone(), running.clone());
        let ident = identity(&cfg);
        std::thread::Builder::new().name("status".into()).spawn(move || {
            let mut cfg = cfg;
            while running.load(Ordering::Relaxed) {
                if let Ok(mut new) = Config::load(CONFIG_PATH) {
                    new.sanitize();
                    if identity(&new) != ident {
                        info!("bridge settings changed; restarting");
                        running.store(false, Ordering::Relaxed);
                    }
                    cfg = new;
                }
                dc_core::status::write(&dc_proto::agent::status_path("bridge"), mon.status(&cfg));
                std::thread::sleep(Duration::from_secs(1));
            }
        })?
    };

    let mut media = MediaTime::new(clocks.remove(0), rate);
    let stop = || !running.load(Ordering::Relaxed);
    let started = inferno.wait_and_start(&mut media, &stop, &dante.name).is_some();
    let result = if started {
        mon.clock_ok.store(true, Ordering::Relaxed);
        info!("\"{}\" running; waiting for the console", dante.name);
        let cfg = settings::load();
        let (mon2, running2) = (mon.clone(), running.clone());
        let (rx_ring2, tx_ring2) = (rx_ring.clone(), tx_ring.clone());
        let audio = std::thread::Builder::new().name("audio".into()).spawn(move || {
            dc_core::rt::pin_to_core(AUDIO_CORE);
            dc_core::rt::set_realtime(AUDIO_PRIORITY);
            console_loop(&cfg, &mut media, &rx_ring2, &tx_ring2, &mon2, &running2);
        })?;
        audio.join().map_err(|_| anyhow!("audio thread panicked"))
    } else {
        Ok(())
    };
    running.store(false, Ordering::Relaxed);
    let _ = status.join();
    inferno.shutdown();
    let _ = std::fs::remove_file(dc_proto::agent::status_path("bridge"));
    result
}

/// Opens the console whenever it is there and runs it until it goes away.
fn console_loop(cfg: &Config, media: &mut MediaTime, rx_ring: &Arc<SharedRing>, tx_ring: &Arc<SharedRing>, mon: &Monitor, running: &AtomicBool) {
    let mut last_problem = String::new();
    while running.load(Ordering::Relaxed) {
        mon.set_console(Console::Opening);
        let problem = match Session::open(cfg, rx_ring, tx_ring, mon) {
            Ok(mut s) => {
                last_problem.clear();
                mon.set_console(Console::Streaming);
                match s.run(media, mon, running) {
                    Ok(()) => continue,
                    Err(e) => format!("{e:#}"),
                }
            }
            Err(e) => format!("{e:#}"),
        };
        mon.set_console(Console::Absent);
        if problem != last_problem {
            warn!("console: {problem}");
            last_problem = problem.clone();
        }
        mon.set_info(json!({ "problem": problem }));
        let until = Instant::now() + Duration::from_secs(1);
        while Instant::now() < until && running.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    mon.set_console(Console::Absent);
}

/// The console's streams while it is connected.
struct Session {
    playback: UsbStream,
    capture: UsbStream,
    rx: RxPath,
    tx: TxPath,
    period: usize,
    usb_rate: u32,
}

impl Session {
    fn open(cfg: &Config, rx_ring: &Arc<SharedRing>, tx_ring: &Arc<SharedRing>, mon: &Monitor) -> Result<Self> {
        let (a, b) = (&cfg.audio, &cfg.bridge);
        if !cards::present(&b.device) {
            bail!("{} is not connected (is the X32 on and its card in USB mode?)", b.device);
        }
        let device = cards::resolve(&b.device)?;
        let rate = a.sample_rate;
        let usb_rate = pick_rate(&device, None, rate)?;
        let period = (b.period as f64 * usb_rate as f64 / rate as f64).round() as usize;
        let usb_cfg = UsbConfig { device: &device, rate: usb_rate, period, periods: b.periods, nearest: false };
        let playback = UsbStream::open(&usb_cfg, Direction::Playback)?;
        let capture = UsbStream::open(&usb_cfg, Direction::Capture)?;
        let n = playback.period();
        if capture.period() != n {
            bail!("playback and capture periods differ ({n} vs {}); try another period", capture.period());
        }
        if !playback.link(&capture) {
            warn!("could not link playback and capture; they will start separately");
        }
        let period_ref = n as f64 * rate as f64 / usb_rate as f64;
        let tuning = Tuning {
            period: n,
            taps: a.taps,
            loop_bw_hz: a.loop_bw_hz,
            ref_rate: rate,
            dev_rate: usb_rate,
            rx_margin: 0.0,
            tx_lead: DANTE_MAX_FRAMES_PER_PACKET,
            tx_latency: a.latency_us as f64 * rate as f64 / 1e6,
            resync_threshold: (rate as f64 / 100.0).max(4.0 * period_ref),
        };
        let rx = RxPath::new(rx_ring.clone(), playback.channels(), mon.rx.clone(), &tuning);
        let tx = TxPath::new(tx_ring.clone(), capture.channels(), mon.tx.clone(), &tuning);
        let latency_ms = (playback.buffer() + n) as f64 * 1000.0 / usb_rate as f64;
        info!(
            "console {device}: {} out / {} in, {usb_rate} Hz, period {n}, {latency_ms:.2} ms after the Dante latency",
            playback.channels(),
            capture.channels()
        );
        mon.set_info(json!({
            "device": device,
            "usb_out": playback.channels(),
            "usb_in": capture.channels(),
            "usb_rate": usb_rate,
            "period": n,
            "added_latency_ms": latency_ms,
        }));
        Ok(Self { playback, capture, rx, tx, period: n, usb_rate })
    }

    /// Pre-filling the playback buffer reaches the start threshold, which starts playback and
    /// (linked) capture on the same USB frame.
    fn restart(&mut self) -> Result<()> {
        self.playback.stop();
        self.capture.stop();
        self.playback.prepare()?;
        self.capture.prepare()?;
        let ch = self.playback.channels();
        let silence = vec![0i32; self.period * ch];
        let mut remaining = self.playback.buffer();
        while remaining > 0 {
            let k = remaining.min(self.period);
            self.playback.write(&silence[..k * ch])?;
            remaining -= k;
        }
        self.rx.unlock();
        self.tx.unlock();
        Ok(())
    }

    /// Runs until stopped (`Ok`) or the card is gone (`Err`).
    fn run(&mut self, media: &mut MediaTime, mon: &Monitor, running: &AtomicBool) -> Result<()> {
        let n = self.period;
        let mut cap_buf = vec![0i32; self.capture.channels() * n];
        let period_time = n as f64 / self.usb_rate as f64;
        let gone = |e: &alsa::Error| e.errno() == libc::ENODEV;
        let mut restart = true;
        let mut failures = 0u32;
        let result = loop {
            if !running.load(Ordering::Relaxed) {
                break Ok(());
            }
            if restart {
                restart = false;
                if let Err(e) = self.restart() {
                    failures += 1;
                    if failures > 10 || e.chain().any(|c| c.downcast_ref::<alsa::Error>().is_some_and(gone)) {
                        break Err(e.context("the console's USB card is gone"));
                    }
                    std::thread::sleep(Duration::from_millis(200));
                    restart = true;
                    continue;
                }
                failures = 0;
            }
            if let Err(e) = self.capture.read(&mut cap_buf) {
                if gone(&e) {
                    break Err(anyhow!("the console's USB card is gone"));
                }
                warn!("capture: {e}, restarting");
                mon.xruns.fetch_add(1, Ordering::Relaxed);
                restart = true;
                continue;
            }
            let woke = Instant::now();
            let now = media.now_rel();
            mon.clock_ok.store(now.is_some(), Ordering::Relaxed);

            let delay = self.playback.delay().unwrap_or(self.playback.buffer() as i64) as f64;
            self.rx.process(now, delay, n);
            if let Err(e) = self.playback.write(&self.rx.out[..n * self.playback.channels()]) {
                if gone(&e) {
                    break Err(anyhow!("the console's USB card is gone"));
                }
                warn!("playback: {e}, restarting");
                mon.xruns.fetch_add(1, Ordering::Relaxed);
                restart = true;
                continue;
            }
            let pending = self.capture.avail().unwrap_or(0).max(0) as f64;
            self.tx.process(now, &cap_buf, pending);
            mon.dsp.store_max(woke.elapsed().as_secs_f64() / period_time);
        };
        self.playback.stop();
        self.capture.stop();
        result
    }
}
