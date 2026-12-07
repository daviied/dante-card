//! One ALSA device (a console's USB card, a USB interface) on its own clock, bridged to two
//! rings on the PTP media clock: `to_dev` is played to the device, the device's capture goes
//! to `from_dev`. Both directions are resampled by `RxPath`/`TxPath` (drift loop).
//!
//! One thread, paced by the device's capture (as in X-PI's engine). Capture and playback are
//! linked so they start on the same sample. Used by x32-remote-mixer for its `dante_usb`
//! backend, where the DSP runs on the Dante clock and the USB device is the second domain.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use alsa::Direction;
use anyhow::{bail, Result};
use log::{info, warn};

use crate::media::MediaTime;
use crate::monitor::PathMonitor;
use crate::paths::{RxPath, Tuning, TxPath};
use crate::pcm::{pick_rate, UsbConfig, UsbStream};
use crate::ring::SharedRing;

pub struct DeviceConfig {
    /// ALSA device, for example "hw:XUSB".
    pub device: String,
    /// Device period and period count.
    pub period: usize,
    pub periods: u32,
    /// Resampler taps (32 = full quality).
    pub taps: usize,
    pub loop_bw_hz: f64,
}

#[derive(Default)]
pub struct DeviceStats {
    pub rx: Arc<PathMonitor>,
    pub tx: Arc<PathMonitor>,
    pub xruns: AtomicU64,
    /// Device rate and channels once open (0 before).
    pub rate: AtomicU64,
    pub in_channels: AtomicU64,
    pub out_channels: AtomicU64,
}

struct Open {
    cap: UsbStream,
    play: UsbStream,
    rx: RxPath,
    tx: TxPath,
    buf: Vec<i32>,
}

fn open(
    cfg: &DeviceConfig,
    rate: u32,
    to_dev: &Arc<SharedRing>,
    from_dev: &Arc<SharedRing>,
    st: &DeviceStats,
) -> Result<Open> {
    let dev_rate = pick_rate(&cfg.device, None, rate)?;
    let uc = UsbConfig {
        device: &cfg.device,
        rate: dev_rate,
        period: cfg.period,
        periods: cfg.periods,
        nearest: false,
    };
    let cap = UsbStream::open(&uc, Direction::Capture)?;
    let play = UsbStream::open(&uc, Direction::Playback)?;
    if !play.link(&cap) {
        warn!(
            "{}: cannot link capture and playback; they start apart",
            cfg.device
        );
    }
    let n = cap.period();
    let dr = rate as f64;
    let period_ref = n as f64 * dr / dev_rate as f64;
    let t = Tuning {
        period: n,
        taps: cfg.taps,
        loop_bw_hz: cfg.loop_bw_hz,
        ref_rate: rate,
        dev_rate,
        rx_margin: 0.0,
        tx_lead: period_ref,
        resync_threshold: (dr / 100.0).max(4.0 * period_ref),
    };
    let rx = RxPath::new(to_dev.clone(), play.channels(), st.rx.clone(), &t);
    let tx = TxPath::new(from_dev.clone(), cap.channels(), st.tx.clone(), &t);
    st.rate.store(dev_rate as u64, Ordering::Relaxed);
    st.in_channels
        .store(cap.channels() as u64, Ordering::Relaxed);
    st.out_channels
        .store(play.channels() as u64, Ordering::Relaxed);
    info!(
        "{}: {dev_rate} Hz, {} in / {} out, period {n}",
        cfg.device,
        cap.channels(),
        play.channels()
    );
    let buf = vec![0; n * cap.channels()];
    Ok(Open {
        cap,
        play,
        rx,
        tx,
        buf,
    })
}

fn start(o: &mut Open) -> Result<()> {
    o.play.stop();
    o.cap.stop();
    o.play.prepare()?;
    o.cap.prepare()?;
    let (n, ch) = (o.play.period(), o.play.channels());
    let silence = vec![0i32; n * ch];
    let mut remaining = o.play.buffer();
    // Pre-filling the playback buffer reaches its start threshold; linked capture starts too.
    while remaining > 0 {
        let k = remaining.min(n);
        o.play.write(&silence[..k * ch])?;
        remaining -= k;
    }
    o.rx.unlock();
    o.tx.unlock();
    Ok(())
}

/// Runs until `stop` is true. Re-opens the device after errors (2 s apart).
pub fn run(
    cfg: &DeviceConfig,
    rate: u32,
    to_dev: Arc<SharedRing>,
    from_dev: Arc<SharedRing>,
    media: &mut MediaTime,
    st: &DeviceStats,
    stop: &dyn Fn() -> bool,
) {
    let mut last = String::new();
    while !stop() {
        let r = open(cfg, rate, &to_dev, &from_dev, st)
            .and_then(|mut o| bridge(&mut o, media, st, stop));
        if let Err(e) = r {
            let text = format!("{e:#}");
            if text != last {
                warn!("{}: {text}", cfg.device);
                last = text;
            }
            st.rate.store(0, Ordering::Relaxed);
            for _ in 0..20 {
                if stop() {
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
        }
    }
}

fn bridge(
    o: &mut Open,
    media: &mut MediaTime,
    st: &DeviceStats,
    stop: &dyn Fn() -> bool,
) -> Result<()> {
    start(o)?;
    let n = o.cap.period();
    let pch = o.play.channels();
    while !stop() {
        if let Err(e) = o.cap.read(&mut o.buf) {
            if e.errno() == libc::ENODEV {
                bail!("the device is gone");
            }
            st.xruns.fetch_add(1, Ordering::Relaxed);
            start(o)?;
            continue;
        }
        let now = media.now_rel();
        let pending = o.cap.avail().unwrap_or(0).max(0) as f64;
        o.tx.process(now, &o.buf, pending);
        let delay = o.play.delay().unwrap_or(o.play.buffer() as i64) as f64;
        o.rx.process(now, delay, n);
        if let Err(e) = o.play.write(&o.rx.out[..n * pch]) {
            if e.errno() == libc::ENODEV {
                bail!("the device is gone");
            }
            st.xruns.fetch_add(1, Ordering::Relaxed);
            start(o)?;
        }
    }
    o.play.stop();
    o.cap.stop();
    Ok(())
}
