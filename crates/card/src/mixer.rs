//! The "Mixer" Dante device: up to 8 stereo inputs (16 receive channels) mixed to one stereo
//! output (2 transmit channels), for use with no console connected. Route any source to its
//! inputs and its output to the USB card or a Bluetooth speaker with the Dante Controller.
//!
//! Both rings are on the PTP media clock, so there is no resampling: every block the thread
//! reads the inputs that are final (presentation time before now) and writes the mix
//! [`DELAY`] samples later, ahead of where the Dante transmitter reads.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Result};
use dc_core::media::MediaTime;
use dc_core::monitor::{gain_of, AtomicF64, Peaks};
use dc_core::resampler::to_sample;
use dc_core::ring::SharedRing;
use dc_proto::config::{clamp_db, Mixer, MIN_DB, MIXER_INPUTS};
use serde_json::{json, Value};

use crate::bridge::DANTE_MAX_FRAMES_PER_PACKET;

pub const INPUT_CHANNELS: usize = 2 * MIXER_INPUTS;
/// Samples per block (1 ms at 48 kHz).
const BLOCK: usize = 48;
/// Output position minus input position: one block of wake-up jitter, one block of work,
/// the largest packet the transmitter reads at once, and a margin.
const DELAY: i64 = (2 * BLOCK) as i64 + DANTE_MAX_FRAMES_PER_PACKET as i64 + 16;

/// Levels the agent changes live; the settings file is the saved copy.
pub struct MixerControl {
    gain_db: [AtomicF64; MIXER_INPUTS],
    mute: [AtomicBool; MIXER_INPUTS],
    labels: std::sync::Mutex<Vec<String>>,
    master_db: AtomicF64,
    master_mute: AtomicBool,
    in_peaks: Peaks,
    out_peaks: Peaks,
    late: std::sync::atomic::AtomicU64,
}

impl MixerControl {
    pub fn new(m: &Mixer) -> Self {
        let c = Self {
            gain_db: Default::default(),
            mute: Default::default(),
            labels: Default::default(),
            master_db: AtomicF64::default(),
            master_mute: AtomicBool::new(false),
            in_peaks: Peaks::new(INPUT_CHANNELS),
            out_peaks: Peaks::new(2),
            late: Default::default(),
        };
        c.configure(m);
        c
    }

    /// Takes the saved levels.
    pub fn configure(&self, m: &Mixer) {
        for (i, input) in m.inputs.iter().take(MIXER_INPUTS).enumerate() {
            self.gain_db[i].store(clamp_db(input.gain_db));
            self.mute[i].store(input.mute, Ordering::Relaxed);
        }
        *self.labels.lock().unwrap() = m.inputs.iter().map(|i| i.label.clone()).collect();
        self.master_db.store(clamp_db(m.master_db));
        self.master_mute.store(m.master_mute, Ordering::Relaxed);
    }

    /// Only the labels (levels change live; the saved ones are taken once, at start).
    pub fn set_labels(&self, m: &Mixer) {
        *self.labels.lock().unwrap() = m.inputs.iter().map(|i| i.label.clone()).collect();
    }

    /// Level and mute now. `input` is 1-based; None = master.
    pub fn get(&self, input: Option<usize>) -> Option<(f64, bool)> {
        match input {
            None => Some((self.master_db.load(), self.master_mute.load(Ordering::Relaxed))),
            Some(i @ 1..=MIXER_INPUTS) => Some((self.gain_db[i - 1].load(), self.mute[i - 1].load(Ordering::Relaxed))),
            Some(_) => None,
        }
    }

    /// A live change. `input` is 1-based; None = master.
    pub fn set(&self, input: Option<usize>, gain_db: Option<f64>, mute: Option<bool>) -> Result<()> {
        let (g, m) = match input {
            None => (&self.master_db, &self.master_mute),
            Some(i @ 1..=MIXER_INPUTS) => (&self.gain_db[i - 1], &self.mute[i - 1]),
            Some(i) => bail!("mixer input {i} does not exist (1-{MIXER_INPUTS})"),
        };
        if let Some(db) = gain_db {
            g.store(clamp_db(db));
        }
        if let Some(on) = mute {
            m.store(on, Ordering::Relaxed);
        }
        Ok(())
    }

    /// Linear gain per input, master applied.
    fn gains(&self) -> [f32; MIXER_INPUTS] {
        let master = if self.master_mute.load(Ordering::Relaxed) { 0.0 } else { gain_of(self.master_db.load(), MIN_DB) };
        std::array::from_fn(|i| if self.mute[i].load(Ordering::Relaxed) { 0.0 } else { (gain_of(self.gain_db[i].load(), MIN_DB) * master) as f32 })
    }

    pub fn status(&self) -> Value {
        let labels = self.labels.lock().unwrap().clone();
        let peaks = self.in_peaks.take_db();
        json!({
            "inputs": (0..MIXER_INPUTS).map(|i| json!({
                "label": labels.get(i).cloned().unwrap_or_default(),
                "gain_db": self.gain_db[i].load(),
                "mute": self.mute[i].load(Ordering::Relaxed),
                "peak_db": [peaks[2 * i], peaks[2 * i + 1]],
            })).collect::<Vec<_>>(),
            "master_db": self.master_db.load(),
            "master_mute": self.master_mute.load(Ordering::Relaxed),
            "out_peak_db": self.out_peaks.take_db(),
            "late_blocks": self.late.load(Ordering::Relaxed),
        })
    }
}

/// Mixes one block. `input` is `frames * INPUT_CHANNELS` interleaved, `out` `frames * 2`.
/// `cur` ramps to `target` across the block so level moves do not click.
fn mix(input: &[f32], out: &mut [i32], cur: &mut [f32; MIXER_INPUTS], target: &[f32; MIXER_INPUTS]) {
    let frames = out.len() / 2;
    let step: [f32; MIXER_INPUTS] = std::array::from_fn(|i| (target[i] - cur[i]) / frames.max(1) as f32);
    for (f, o) in out.chunks_exact_mut(2).enumerate() {
        let src = &input[f * INPUT_CHANNELS..][..INPUT_CHANNELS];
        let (mut l, mut r) = (0.0f32, 0.0f32);
        for i in 0..MIXER_INPUTS {
            cur[i] += step[i];
            l += src[2 * i] * cur[i];
            r += src[2 * i + 1] * cur[i];
        }
        o[0] = to_sample(l);
        o[1] = to_sample(r);
    }
    *cur = *target;
}

/// Runs the mixer until `stop` is true.
pub fn run(ctl: &Arc<MixerControl>, rx: &Arc<SharedRing>, tx: &Arc<SharedRing>, media: &mut MediaTime, tx_latency: f64, stop: &dyn Fn() -> bool) {
    let mut input = vec![0f32; BLOCK * INPUT_CHANNELS];
    let mut raw = vec![0i32; BLOCK * INPUT_CHANNELS];
    let mut out = vec![0i32; BLOCK * 2];
    let mut cur = ctl.gains();
    // Next input position to mix.
    let mut r: Option<i64> = None;
    let ring_quarter = (rx.frames() / 4) as i64;
    while !stop() {
        std::thread::sleep(Duration::from_micros(500));
        let Some(now) = media.now_rel() else {
            r = None;
            continue;
        };
        let final_end = now.floor() as i64;
        let mut pos = match r {
            Some(p) if final_end - p < ring_quarter && p <= final_end => p,
            // First block, or after a stall: start from now.
            _ => {
                tx.clear();
                final_end - BLOCK as i64
            }
        };
        let target = ctl.gains();
        while pos + BLOCK as i64 <= final_end {
            // The transmitter reads `now - tx_latency` onwards: writing behind that is too late.
            if pos + DELAY < (now - tx_latency) as i64 + DANTE_MAX_FRAMES_PER_PACKET as i64 {
                ctl.late.fetch_add(1, Ordering::Relaxed);
            }
            rx.read_frames_raw(pos, BLOCK, &mut raw);
            ctl.in_peaks.note(&raw, INPUT_CHANNELS);
            for (d, s) in input.iter_mut().zip(&raw) {
                *d = *s as f32;
            }
            mix(&input, &mut out, &mut cur, &target);
            ctl.out_peaks.note(&out, 2);
            for (f, frame) in out.chunks_exact(2).enumerate() {
                tx.write_frame(pos + DELAY + f as i64, frame);
            }
            tx.publish();
            pos += BLOCK as i64;
        }
        r = Some(pos);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mixes_stereo_pairs_with_gain() {
        let mut m = Mixer::default();
        m.inputs[1].gain_db = -6.0206;
        m.inputs[2].mute = true;
        let ctl = MixerControl::new(&m);
        let g = ctl.gains();
        assert!((g[0] - 1.0).abs() < 1e-6 && (g[1] - 0.5).abs() < 1e-4 && g[2] == 0.0);
        // Input 1 = (1000, 2000), input 2 = (4000, 0), input 3 muted, the rest silent.
        let mut frame = [0.0f32; INPUT_CHANNELS];
        frame[..6].copy_from_slice(&[1000.0, 2000.0, 4000.0, 0.0, 9999.0, 9999.0]);
        let input: Vec<f32> = frame.iter().cycle().take(4 * INPUT_CHANNELS).copied().collect();
        let mut out = vec![0i32; 8];
        let mut cur = g;
        mix(&input, &mut out, &mut cur, &g);
        assert!((out[6] - 3000).abs() <= 1 && (out[7] - 2000).abs() <= 1, "{out:?}");
    }

    #[test]
    fn master_and_live_changes() {
        let ctl = MixerControl::new(&Mixer::default());
        ctl.set(None, Some(-20.0), None).unwrap();
        assert!((ctl.gains()[0] - 0.1).abs() < 1e-6);
        ctl.set(Some(8), None, Some(true)).unwrap();
        assert_eq!(ctl.gains()[7], 0.0);
        assert!(ctl.set(Some(9), Some(0.0), None).is_err());
        ctl.set(Some(1), Some(99.0), None).unwrap();
        assert_eq!(ctl.get(Some(1)), Some((12.0, false)));
        assert_eq!(ctl.get(Some(9)), None);
    }
}
