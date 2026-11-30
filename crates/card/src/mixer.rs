//! The "Mixer" Dante device: 8 stereo inputs (16 receive channels) mixed to one stereo mix,
//! sent on 4 stereo outputs (8 transmit channels) that each have their own level and mute. For
//! use with no console connected: route sources to its inputs and its outputs to the USB card,
//! Bluetooth speakers or other Dante devices with the Dante Controller. Each output has a
//! 24-band graphic EQ before its level.
//!
//! Both rings are on the PTP media clock, so there is no resampling: every block the thread
//! reads the inputs that are final (presentation time before now) and writes the mix
//! [`DELAY`] samples later, ahead of where the Dante transmitter reads (now, see dc_core::ring).

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use dc_core::eq::GraphicEq;
use dc_core::media::MediaTime;
use dc_core::monitor::{gain_of, AtomicF64, Peaks};
use dc_core::resampler::to_sample;
use dc_core::ring::SharedRing;
use dc_proto::config::{clamp_db, clamp_eq_db, eq_freqs, MixTarget, Mixer, EQ_BANDS, MIN_DB, MIXER_INPUTS, MIXER_OUTPUTS};
use serde_json::{json, Value};

use crate::bridge::DANTE_MAX_FRAMES_PER_PACKET;

pub const INPUT_CHANNELS: usize = 2 * MIXER_INPUTS;
pub const OUTPUT_CHANNELS: usize = 2 * MIXER_OUTPUTS;
/// Samples per block (1 ms at 48 kHz).
const BLOCK: usize = 48;
/// Output position minus input position: one block of wake-up jitter, one block of work,
/// the largest packet the transmitter reads at once, and 5 ms for CPU stalls (4.3 ms seen).
const DELAY: i64 = (2 * BLOCK) as i64 + DANTE_MAX_FRAMES_PER_PACKET as i64 + 240;

/// One level and mute.
#[derive(Default)]
struct Fader {
    db: AtomicF64,
    mute: AtomicBool,
}

impl Fader {
    fn linear(&self) -> f64 {
        if self.mute.load(Ordering::Relaxed) {
            0.0
        } else {
            gain_of(self.db.load(), MIN_DB)
        }
    }

    fn take(&self, db: f64, mute: bool) {
        self.db.store(clamp_db(db));
        self.mute.store(mute, Ordering::Relaxed);
    }
}

/// One output's graphic EQ.
#[derive(Default)]
struct EqControl {
    on: AtomicBool,
    bands: [AtomicF64; EQ_BANDS],
}

/// Levels the agent changes live; the settings file is the saved copy.
pub struct MixerControl {
    inputs: [Fader; MIXER_INPUTS],
    master: Fader,
    outputs: [Fader; MIXER_OUTPUTS],
    eq: [EqControl; MIXER_OUTPUTS],
    /// Counts EQ changes, so the mixer thread computes filters only after one.
    eq_version: AtomicU64,
    in_labels: Mutex<Vec<String>>,
    out_labels: Mutex<Vec<String>>,
    in_peaks: Peaks,
    /// The stereo mix after the master, before the output levels.
    mix_peaks: Peaks,
    out_peaks: Peaks,
    late: AtomicU64,
}

impl MixerControl {
    pub fn new(m: &Mixer) -> Self {
        let c = Self {
            inputs: Default::default(),
            master: Fader::default(),
            outputs: Default::default(),
            eq: Default::default(),
            eq_version: AtomicU64::default(),
            in_labels: Mutex::default(),
            out_labels: Mutex::default(),
            in_peaks: Peaks::new(INPUT_CHANNELS),
            mix_peaks: Peaks::new(2),
            out_peaks: Peaks::new(OUTPUT_CHANNELS),
            late: AtomicU64::default(),
        };
        c.configure(m);
        c
    }

    /// Takes the saved levels.
    pub fn configure(&self, m: &Mixer) {
        for (f, x) in self.inputs.iter().zip(&m.inputs) {
            f.take(x.gain_db, x.mute);
        }
        for (f, x) in self.outputs.iter().zip(&m.outputs) {
            f.take(x.gain_db, x.mute);
        }
        self.master.take(m.master_db, m.master_mute);
        for (c, e) in self.eq.iter().zip(&m.eq) {
            c.on.store(e.on, Ordering::Relaxed);
            for (b, g) in c.bands.iter().zip(&e.bands) {
                b.store(clamp_eq_db(*g));
            }
        }
        self.eq_version.fetch_add(1, Ordering::Release);
        self.set_labels(m);
    }

    /// Only the labels (levels change live; the saved ones are taken once, at start).
    pub fn set_labels(&self, m: &Mixer) {
        *self.in_labels.lock().unwrap() = m.inputs.iter().map(|i| i.label.clone()).collect();
        *self.out_labels.lock().unwrap() = m.outputs.iter().map(|i| i.label.clone()).collect();
    }

    fn fader(&self, t: MixTarget) -> Option<&Fader> {
        match t {
            MixTarget::Master => Some(&self.master),
            MixTarget::Input(i) => i.checked_sub(1).and_then(|i| self.inputs.get(i)),
            MixTarget::Output(o) => o.checked_sub(1).and_then(|o| self.outputs.get(o)),
        }
    }

    /// Level and mute now.
    pub fn get(&self, t: MixTarget) -> Option<(f64, bool)> {
        self.fader(t).map(|f| (f.db.load(), f.mute.load(Ordering::Relaxed)))
    }

    /// A live change.
    pub fn set(&self, t: MixTarget, gain_db: Option<f64>, mute: Option<bool>) -> anyhow::Result<()> {
        let f = self.fader(t).ok_or_else(|| anyhow::anyhow!("no mixer {t:?}"))?;
        if let Some(db) = gain_db {
            f.db.store(clamp_db(db));
        }
        if let Some(on) = mute {
            f.mute.store(on, Ordering::Relaxed);
        }
        Ok(())
    }

    /// A live EQ change of `output` (1-4): one band (1-24), all bands, and/or on/off.
    pub fn set_eq(&self, output: usize, band: Option<usize>, gain_db: Option<f64>, bands: Option<&[f64]>, on: Option<bool>) -> anyhow::Result<()> {
        let c = output.checked_sub(1).and_then(|o| self.eq.get(o)).ok_or_else(|| anyhow::anyhow!("no mixer output {output}"))?;
        let one = match (band, gain_db) {
            (Some(b), Some(g)) => Some((c.bands.get(b.wrapping_sub(1)).ok_or_else(|| anyhow::anyhow!("no EQ band {b} (1-{EQ_BANDS})"))?, g)),
            (None, None) => None,
            _ => anyhow::bail!("give both band and gain_db"),
        };
        if bands.is_some_and(|b| b.len() != EQ_BANDS) {
            anyhow::bail!("bands needs {EQ_BANDS} values");
        }
        for (b, g) in c.bands.iter().zip(bands.unwrap_or(&[])) {
            b.store(clamp_eq_db(*g));
        }
        if let Some((b, g)) = one {
            b.store(clamp_eq_db(g));
        }
        if let Some(on) = on {
            c.on.store(on, Ordering::Relaxed);
        }
        self.eq_version.fetch_add(1, Ordering::Release);
        Ok(())
    }

    fn eq_of(&self, o: usize) -> (bool, [f64; EQ_BANDS]) {
        let c = &self.eq[o];
        (c.on.load(Ordering::Relaxed), std::array::from_fn(|b| c.bands[b].load()))
    }

    /// Linear gain per input, master applied.
    fn gains(&self) -> [f32; MIXER_INPUTS] {
        let master = self.master.linear();
        std::array::from_fn(|i| (self.inputs[i].linear() * master) as f32)
    }

    fn out_gains(&self) -> [f32; MIXER_OUTPUTS] {
        std::array::from_fn(|o| self.outputs[o].linear() as f32)
    }

    pub fn status(&self) -> Value {
        let (inl, outl) = (self.in_labels.lock().unwrap().clone(), self.out_labels.lock().unwrap().clone());
        let (ip, op) = (self.in_peaks.take_db(), self.out_peaks.take_db());
        let strip = |f: &Fader, label: Option<&String>, peaks: &[f64]| {
            json!({
                "label": label.cloned().unwrap_or_default(),
                "gain_db": f.db.load(),
                "mute": f.mute.load(Ordering::Relaxed),
                "peak_db": [peaks[0], peaks[1]],
            })
        };
        json!({
            "inputs": self.inputs.iter().enumerate().map(|(i, f)| strip(f, inl.get(i), &ip[2 * i..])).collect::<Vec<_>>(),
            "outputs": self.outputs.iter().enumerate().map(|(o, f)| {
                let mut v = strip(f, outl.get(o), &op[2 * o..]);
                let (on, bands) = self.eq_of(o);
                v["eq"] = json!({ "on": on, "bands": bands });
                v
            }).collect::<Vec<_>>(),
            "eq_freqs": eq_freqs(),
            "master_db": self.master.db.load(),
            "master_mute": self.master.mute.load(Ordering::Relaxed),
            "out_peak_db": self.mix_peaks.take_db(),
            "late_blocks": self.late.load(Ordering::Relaxed),
        })
    }
}

/// Mixes one block. `input` is `frames * INPUT_CHANNELS` interleaved; `mixf` and `mix` get
/// the stereo mix (`frames * 2`). Gains ramp to their targets across the block so level moves
/// do not click.
fn mix(input: &[f32], mixf: &mut [f32], mix: &mut [i32], g: &mut [f32; MIXER_INPUTS], gt: &[f32; MIXER_INPUTS]) {
    let frames = mix.len() / 2;
    let n = frames.max(1) as f32;
    let gs: [f32; MIXER_INPUTS] = std::array::from_fn(|i| (gt[i] - g[i]) / n);
    for f in 0..frames {
        let src = &input[f * INPUT_CHANNELS..][..INPUT_CHANNELS];
        let (mut l, mut r) = (0.0f32, 0.0f32);
        for i in 0..MIXER_INPUTS {
            g[i] += gs[i];
            l += src[2 * i] * g[i];
            r += src[2 * i + 1] * g[i];
        }
        (mixf[2 * f], mixf[2 * f + 1]) = (l, r);
        mix[2 * f] = to_sample(l);
        mix[2 * f + 1] = to_sample(r);
    }
    *g = *gt;
}

/// The outputs (`out` is `frames * OUTPUT_CHANNELS`): the mix through each output's EQ, then
/// its level, ramped like the inputs. `tmp` is scratch, as long as `mixf`.
fn outputs(mixf: &[f32], out: &mut [i32], eqs: &mut [GraphicEq; MIXER_OUTPUTS], tmp: &mut [f32], o: &mut [f32; MIXER_OUTPUTS], ot: &[f32; MIXER_OUTPUTS]) {
    let frames = mixf.len() / 2;
    let n = frames.max(1) as f32;
    for k in 0..MIXER_OUTPUTS {
        tmp.copy_from_slice(mixf);
        eqs[k].process(tmp);
        let step = (ot[k] - o[k]) / n;
        let mut gain = o[k];
        for f in 0..frames {
            gain += step;
            out[f * OUTPUT_CHANNELS + 2 * k] = to_sample(tmp[2 * f] * gain);
            out[f * OUTPUT_CHANNELS + 2 * k + 1] = to_sample(tmp[2 * f + 1] * gain);
        }
    }
    *o = *ot;
}

/// Runs the mixer until `stop` is true.
pub fn run(ctl: &Arc<MixerControl>, rx: &Arc<SharedRing>, tx: &Arc<SharedRing>, media: &mut MediaTime, rate: u32, stop: &dyn Fn() -> bool) {
    let mut input = vec![0f32; BLOCK * INPUT_CHANNELS];
    let mut raw = vec![0i32; BLOCK * INPUT_CHANNELS];
    let mut mixed = vec![0i32; BLOCK * 2];
    let mut mixf = vec![0f32; BLOCK * 2];
    let mut tmp = vec![0f32; BLOCK * 2];
    let mut eqs: [GraphicEq; MIXER_OUTPUTS] = std::array::from_fn(|_| GraphicEq::new(rate));
    let mut eq_seen = u64::MAX;
    let mut out = vec![0i32; BLOCK * OUTPUT_CHANNELS];
    let mut g = ctl.gains();
    let mut o = ctl.out_gains();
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
        let (gt, ot) = (ctl.gains(), ctl.out_gains());
        let v = ctl.eq_version.load(Ordering::Acquire);
        if v != eq_seen {
            eq_seen = v;
            for (k, eq) in eqs.iter_mut().enumerate() {
                let (on, bands) = ctl.eq_of(k);
                eq.set(on, &bands);
            }
        }
        while pos + BLOCK as i64 <= final_end {
            // The transmitter reads from now to one packet beyond: writing behind that is too late.
            if pos + DELAY < now as i64 + DANTE_MAX_FRAMES_PER_PACKET as i64 {
                ctl.late.fetch_add(1, Ordering::Relaxed);
            }
            rx.read_frames_raw(pos, BLOCK, &mut raw);
            crate::tap::note("Mixer in", &raw);
            ctl.in_peaks.note(&raw, INPUT_CHANNELS);
            for (d, s) in input.iter_mut().zip(&raw) {
                *d = *s as f32;
            }
            mix(&input, &mut mixf, &mut mixed, &mut g, &gt);
            outputs(&mixf, &mut out, &mut eqs, &mut tmp, &mut o, &ot);
            crate::tap::note("Mixer out", &out);
            ctl.mix_peaks.note(&mixed, 2);
            ctl.out_peaks.note(&out, OUTPUT_CHANNELS);
            for (f, frame) in out.chunks_exact(OUTPUT_CHANNELS).enumerate() {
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
    fn mixes_stereo_pairs_to_every_output() {
        let mut m = Mixer::default();
        m.inputs[1].gain_db = -6.0206;
        m.inputs[2].mute = true;
        m.outputs[1].gain_db = -6.0206;
        m.outputs[3].mute = true;
        let ctl = MixerControl::new(&m);
        let (g, o) = (ctl.gains(), ctl.out_gains());
        assert!((g[0] - 1.0).abs() < 1e-6 && (g[1] - 0.5).abs() < 1e-4 && g[2] == 0.0);
        // Input 1 = (1000, 2000), input 2 = (4000, 0), input 3 muted, the rest silent.
        let mut frame = [0.0f32; INPUT_CHANNELS];
        frame[..6].copy_from_slice(&[1000.0, 2000.0, 4000.0, 0.0, 9999.0, 9999.0]);
        let input: Vec<f32> = frame.iter().cycle().take(4 * INPUT_CHANNELS).copied().collect();
        let (mut mixed, mut out) = (vec![0i32; 8], vec![0i32; 4 * OUTPUT_CHANNELS]);
        let (mut mixf, mut tmp) = (vec![0f32; 8], vec![0f32; 8]);
        let mut eqs: [GraphicEq; MIXER_OUTPUTS] = std::array::from_fn(|_| GraphicEq::new(48_000));
        let (mut gc, mut oc) = (g, o);
        mix(&input, &mut mixf, &mut mixed, &mut gc, &g);
        outputs(&mixf, &mut out, &mut eqs, &mut tmp, &mut oc, &o);
        assert!((mixed[6] - 3000).abs() <= 1 && (mixed[7] - 2000).abs() <= 1, "{mixed:?}");
        let last = &out[3 * OUTPUT_CHANNELS..];
        assert!((last[0] - 3000).abs() <= 1 && (last[1] - 2000).abs() <= 1, "{last:?}");
        assert!((last[2] - 1500).abs() <= 1 && (last[3] - 1000).abs() <= 1, "{last:?}");
        assert_eq!(&last[6..8], &[0, 0]);
    }

    #[test]
    fn master_outputs_and_live_changes() {
        let ctl = MixerControl::new(&Mixer::default());
        ctl.set(MixTarget::Master, Some(-20.0), None).unwrap();
        assert!((ctl.gains()[0] - 0.1).abs() < 1e-6);
        ctl.set(MixTarget::Input(8), None, Some(true)).unwrap();
        assert_eq!(ctl.gains()[7], 0.0);
        ctl.set(MixTarget::Output(4), Some(-6.0206), None).unwrap();
        assert!((ctl.out_gains()[3] - 0.5).abs() < 1e-4);
        assert!(ctl.set(MixTarget::Input(9), Some(0.0), None).is_err());
        assert!(ctl.set(MixTarget::Output(5), Some(0.0), None).is_err());
        ctl.set(MixTarget::Input(1), Some(99.0), None).unwrap();
        assert_eq!(ctl.get(MixTarget::Input(1)), Some((12.0, false)));
        ctl.set_eq(2, Some(24), Some(-20.0), None, Some(false)).unwrap();
        assert_eq!(ctl.eq_of(1).1[23], -12.0);
        assert!(!ctl.eq_of(1).0);
        assert!(ctl.set_eq(5, None, None, None, Some(true)).is_err());
        assert!(ctl.set_eq(1, Some(25), Some(1.0), None, None).is_err());
        assert!(ctl.set_eq(1, None, None, Some(&[1.0; 3]), None).is_err());
    }
}
