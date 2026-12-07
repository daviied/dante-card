//! Resampled audio paths between a Dante ring (PTP media clock) and an ALSA device (its own
//! clock): RX = Dante -> device, TX = device -> Dante.
//!
//! Each path measures a phase error against the media clock every period, using the ALSA
//! delay/avail counters so that thread wake-up jitter cancels out, and a PI drift loop turns
//! it into a read step of `ratio * (1 +- u)`. Ring channel `i` maps to device channel `i`;
//! extra channels on either side are silent.
//!
//! The device may run at another nominal rate (a 44.1 kHz Bluetooth phone against 48 kHz);
//! the ring is always in Dante samples and the interpolator steps by the nominal ratio.

use std::sync::Arc;

use log::warn;

use crate::drift::DriftLoop;
use crate::monitor::PathMonitor;
use crate::resampler::{to_sample, Interpolator};
use crate::ring::SharedRing;

pub struct Tuning {
    /// The device's period, in its frames.
    pub period: usize,
    pub taps: usize,
    pub loop_bw_hz: f64,
    /// Dante rate: the ring and every sample count below are at this rate.
    pub ref_rate: u32,
    /// The device's rate.
    pub dev_rate: u32,
    /// RX: extra samples kept between "data is final" and what we read.
    pub rx_margin: f64,
    /// TX: samples kept ahead of the transmitter's read position (the media clock now),
    /// beyond one period. At least one packet, plus room for wake-up delays.
    pub tx_lead: f64,
    /// Phase errors above this are fixed by jumping instead of slewing.
    pub resync_threshold: f64,
}

impl Tuning {
    /// Dante samples per device frame.
    fn ratio(&self) -> f64 {
        self.ref_rate as f64 / self.dev_rate as f64
    }

    fn drift_loop(&self) -> DriftLoop {
        DriftLoop::new(
            self.ref_rate as f64,
            self.period as f64 / self.dev_rate as f64,
            self.loop_bw_hz,
        )
    }
}

/// Dante ring -> device.
pub struct RxPath {
    ring: Arc<SharedRing>,
    dev_channels: usize,
    interp: Interpolator,
    lp: DriftLoop,
    locked: bool,
    /// Ring position of the next output frame.
    pos: f64,
    /// Ring samples per device frame (ratio with the drift correction).
    step: f64,
    ratio: f64,
    delay_ref: f64,
    delay_alpha: f64,
    margin: f64,
    resync_threshold: f64,
    input: Vec<f32>,
    frame: Vec<f32>,
    /// This period's output for the device, interleaved, `dev_channels` wide.
    pub out: Vec<i32>,
    mon: Arc<PathMonitor>,
}

impl RxPath {
    pub fn new(
        ring: Arc<SharedRing>,
        dev_channels: usize,
        mon: Arc<PathMonitor>,
        t: &Tuning,
    ) -> Self {
        let ratio = t.ratio();
        let interp = Interpolator::with_ratio(t.taps, ratio);
        let ring_ch = ring.channels();
        let max_in = (t.period as f64 * ratio * 1.01).ceil() as usize + interp.taps() + 4;
        Self {
            dev_channels,
            lp: t.drift_loop(),
            locked: false,
            pos: 0.0,
            step: ratio,
            ratio,
            delay_ref: 0.0,
            delay_alpha: t.period as f64 / t.dev_rate as f64 / 2.0,
            margin: t.rx_margin,
            resync_threshold: t.resync_threshold,
            input: vec![0.0; max_in * ring_ch],
            frame: vec![0.0; ring_ch],
            out: vec![0; t.period * dev_channels],
            interp,
            ring,
            mon,
        }
    }

    pub fn unlock(&mut self) {
        self.locked = false;
    }

    /// Fills `self.out` with the next `n` frames. `delay` is the playback queue depth right now
    /// (device frames); the first new frame is heard after it drains.
    pub fn process(&mut self, media: Option<f64>, delay: f64, n: usize) {
        if self.out.len() < n * self.dev_channels {
            self.out.resize(n * self.dev_channels, 0);
        }
        let Some(now) = media else {
            self.out.fill(0);
            self.locked = false;
            return;
        };
        if !self.locked {
            self.delay_ref = delay;
        } else {
            self.delay_ref += self.delay_alpha * (delay - self.delay_ref);
        }
        // Everything read this period (n frames plus the filter's look-ahead) must be final.
        let target_head = now
            - ((self.delay_ref + n as f64) * self.ratio + self.interp.post() as f64 + self.margin);
        if !self.locked {
            self.step = self.ratio * (1.0 + self.lp.correction());
            self.pos = target_head + self.step * delay;
            self.lp.reset_error();
            self.locked = true;
        }
        let head = self.pos - self.step * delay;
        let mut err = target_head - head;
        if err.abs() > self.resync_threshold {
            warn!("RX: phase error {err:.1} samples, re-syncing (clock step or stall)");
            self.pos += err;
            self.lp.reset_error();
            self.mon.resync();
            err = 0.0;
        }
        self.step = self.ratio * (1.0 + self.lp.update(err));
        self.mon
            .update(self.lp.correction(), self.lp.filtered_error(), err.abs());

        let ch = self.ring.channels();
        let first = self.pos.floor() as i64 - self.interp.pre() as i64;
        let last =
            (self.pos + (n - 1) as f64 * self.step).floor() as i64 + self.interp.post() as i64;
        let count = (last - first + 1) as usize;
        if count * ch > self.input.len() {
            self.input.resize(count * ch, 0.0);
        }
        self.ring.read_frames(first, count, &mut self.input);

        let dc = self.dev_channels;
        let mut x = self.pos - first as f64;
        for f in 0..n {
            self.interp.interpolate(&self.input, ch, x, &mut self.frame);
            let dst = &mut self.out[f * dc..][..dc];
            for (c, d) in dst.iter_mut().enumerate() {
                *d = self.frame.get(c).map_or(0, |&v| to_sample(v));
            }
            x += self.step;
        }
        self.pos += n as f64 * self.step;
    }
}

/// Device -> Dante ring.
pub struct TxPath {
    ring: Arc<SharedRing>,
    dev_channels: usize,
    interp: Interpolator,
    lp: DriftLoop,
    locked: bool,
    /// Captured audio (one entry per ring channel), interleaved; `hist[0]` is device frame
    /// `hist_base`.
    hist: Vec<f32>,
    hist_base: i64,
    hist_frames: usize,
    /// Device frame position (fractional) feeding the next ring sample.
    x: f64,
    /// Next ring position to write.
    w: i64,
    /// Device frames per Dante sample (ratio with the drift correction).
    step: f64,
    ratio: f64,
    pending_ref: f64,
    pending_alpha: f64,
    /// One device period, in Dante samples.
    period: f64,
    lead: f64,
    resync_threshold: f64,
    /// Phase error averaged before the drift loop sees it (0 = off), for bursty sources.
    err_avg: f64,
    err_alpha: f64,
    period_s: f64,
    frame: Vec<f32>,
    sample_frame: Vec<i32>,
    mon: Arc<PathMonitor>,
}

impl TxPath {
    pub fn new(
        ring: Arc<SharedRing>,
        dev_channels: usize,
        mon: Arc<PathMonitor>,
        t: &Tuning,
    ) -> Self {
        let ratio = 1.0 / t.ratio();
        let interp = Interpolator::with_ratio(t.taps, ratio);
        let ring_ch = ring.channels();
        let capacity = 8 * t.period + 4 * interp.taps();
        let mut s = Self {
            dev_channels,
            lp: t.drift_loop(),
            locked: false,
            hist: vec![0.0; capacity * ring_ch],
            hist_base: 0,
            hist_frames: 0,
            x: 0.0,
            w: 0,
            step: ratio,
            ratio,
            pending_ref: 0.0,
            pending_alpha: t.period as f64 / t.dev_rate as f64 / 2.0,
            period: t.period as f64 / ratio,
            lead: t.tx_lead,
            resync_threshold: t.resync_threshold,
            err_avg: 0.0,
            err_alpha: 0.0,
            period_s: t.period as f64 / t.dev_rate as f64,
            frame: vec![0.0; ring_ch],
            sample_frame: vec![0; ring_ch],
            interp,
            ring,
            mon,
        };
        s.reset_history(0);
        s
    }

    /// Averages the phase error over about `seconds` before the drift loop sees it. A
    /// Bluetooth phone delivers in packets up to ~35 ms apart.
    pub fn smooth_error(&mut self, seconds: f64) {
        self.err_alpha = if seconds > 0.0 {
            (self.period_s / seconds).min(1.0)
        } else {
            0.0
        };
    }

    fn reset_history(&mut self, next: i64) {
        let taps = self.interp.taps();
        self.hist[..taps * self.ring.channels()].fill(0.0);
        self.hist_frames = taps;
        self.hist_base = next - taps as i64;
    }

    pub fn unlock(&mut self) {
        self.locked = false;
        let next = self.hist_base + self.hist_frames as i64;
        self.reset_history(next);
        // Otherwise the transmitter keeps reading old audio from the ring.
        self.ring.clear();
    }

    /// `captured` is one period of interleaved device frames; `pending` how many more frames
    /// were already waiting in the capture buffer.
    pub fn process(&mut self, media: Option<f64>, captured: &[i32], pending: f64) {
        let ch = self.ring.channels();
        let dc = self.dev_channels;
        let n = captured.len() / dc;
        if (self.hist_frames + n) * ch > self.hist.len() {
            warn!("TX: input history overflow, re-syncing");
            self.unlock();
            if (self.hist_frames + n) * ch > self.hist.len() {
                self.hist.resize((self.hist_frames + n) * ch, 0.0);
            }
        }
        let dst = &mut self.hist[self.hist_frames * ch..(self.hist_frames + n) * ch];
        for (d, s) in dst.chunks_exact_mut(ch).zip(captured.chunks_exact(dc)) {
            for (c, dv) in d.iter_mut().enumerate() {
                *dv = s.get(c).map_or(0.0, |&v| v as f32);
            }
        }
        self.hist_frames += n;
        let captured_end = self.hist_base + self.hist_frames as i64;

        let Some(now) = media else {
            self.locked = false;
            self.compact();
            return;
        };

        if !self.locked {
            self.pending_ref = pending;
        } else {
            self.pending_ref += self.pending_alpha * (pending - self.pending_ref);
        }
        // Ring position the newest frame should land on: ahead of the transmitter's read
        // position by a period, the filter look-ahead, the capture queue and the lead.
        let target = now
            + self.period
            + (self.interp.post() as f64 + self.pending_ref) / self.ratio
            + self.lead;
        if !self.locked {
            self.x = (captured_end - 1 - self.interp.post() as i64) as f64;
            self.step = self.ratio * (1.0 - self.lp.correction());
            self.w = (target - (captured_end as f64 + pending - self.x) / self.step).round() as i64;
            self.lp.reset_error();
            self.err_avg = 0.0;
            self.locked = true;
        }
        let pos_for_now = self.w as f64 + (captured_end as f64 + pending - self.x) / self.step;
        let mut err = target - pos_for_now;
        if err.abs() > self.resync_threshold {
            warn!("TX: phase error {err:.1} samples, re-syncing (clock step or stall)");
            self.w += err.round() as i64;
            self.lp.reset_error();
            self.mon.resync();
            self.err_avg = 0.0;
            err = 0.0;
        }
        let loop_err = if self.err_alpha > 0.0 {
            self.err_avg += self.err_alpha * (err - self.err_avg);
            self.err_avg
        } else {
            err
        };
        // Behind (err > 0): emit more output per input.
        self.step = self.ratio * (1.0 - self.lp.update(loop_err));
        self.mon
            .update(self.lp.correction(), self.lp.filtered_error(), err.abs());

        let post = self.interp.post() as i64;
        while self.x.floor() as i64 + post < captured_end {
            let rel = self.x - self.hist_base as f64;
            self.interp
                .interpolate(&self.hist, ch, rel, &mut self.frame);
            for (d, s) in self.sample_frame.iter_mut().zip(&self.frame) {
                *d = to_sample(*s);
            }
            self.ring.write_frame(self.w, &self.sample_frame);
            self.w += 1;
            self.x += self.step;
        }
        self.ring.publish();
        self.compact();
    }

    /// Drops history the filter can no longer reach.
    fn compact(&mut self) {
        let ch = self.ring.channels();
        let keep_from = if self.locked {
            self.x.floor() as i64 - self.interp.pre() as i64
        } else {
            self.hist_base + self.hist_frames as i64 - self.interp.taps() as i64
        };
        let stale = (keep_from - self.hist_base).clamp(0, self.hist_frames as i64) as usize;
        if stale > 0 {
            self.hist.copy_within(stale * ch..self.hist_frames * ch, 0);
            self.hist_frames -= stale;
            self.hist_base += stale as i64;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tuning(dev_rate: u32) -> Tuning {
        Tuning {
            period: 32,
            taps: 32,
            loop_bw_hz: 0.1,
            ref_rate: 48_000,
            dev_rate,
            rx_margin: 0.0,
            tx_lead: 32.0,
            resync_threshold: 480.0,
        }
    }

    /// A device running 80 ppm fast against the media clock: the RX loop learns the offset
    /// and keeps the phase error small, with no re-syncs.
    #[test]
    fn rx_locks_to_a_fast_device() {
        let ring = SharedRing::new(8192, 2);
        for p in 0..8192 {
            ring.write_frame(p, &[(p as i32) << 8, 0]);
        }
        let mon = Arc::new(PathMonitor::default());
        let mut rx = RxPath::new(ring.clone(), 2, mon.clone(), &tuning(48_000));
        let ppm = 80e-6;
        let mut dev_frames = 0.0f64;
        for _ in 0..30_000 {
            // Media time advances by one period of the (fast) device's frames.
            let now = 1000.0 + dev_frames / (1.0 + ppm);
            rx.process(Some(now), 64.0, 32);
            dev_frames += 32.0;
        }
        let snap = mon.snapshot();
        assert_eq!(snap["resyncs"], 0);
        assert!(
            (mon.ppm() - (-80.0)).abs() < 5.0 && (mon.ppm()).abs() > 70.0,
            "ppm {}",
            mon.ppm()
        );
    }

    #[test]
    fn tx_writes_ahead_of_the_reader() {
        let ring = SharedRing::new(8192, 2);
        let mon = Arc::new(PathMonitor::default());
        let mut tx = TxPath::new(ring.clone(), 2, mon.clone(), &tuning(48_000));
        let block = vec![1000i32 << 8; 64];
        let mut now = 2000.0;
        for _ in 0..2000 {
            tx.process(Some(now), &block, 0.0);
            now += 32.0;
        }
        assert_eq!(mon.snapshot()["resyncs"], 0);
        // The transmitter reads now, and up to one packet (32) beyond: those must hold our audio.
        let mut out = [0i32; 2];
        ring.read_frames_raw(now as i64 + 24, 1, &mut out);
        assert_eq!(out, [1000 << 8, 1000 << 8]);
    }
}
