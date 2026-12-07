//! Polyphase windowed-sinc fractional-delay interpolator.
//!
//! The X32 runs on its own word clock and Dante runs on PTP, so the two drift apart by up to
//! ~100 ppm. At equal nominal rates the read position advances by `1 ± tiny` per output
//! frame, so what we need is a high-quality fractional delay, not a classic rate converter.
//! With the cutoff at Nyquist and a Kaiser window, 32 taps give a worst-case error below
//! -75 dB up to 20 kHz (16 taps: -43 dB) at a group delay of `taps / 2` samples.
//!
//! A console at a different rate (an SQ at 96 kHz next to Dante or a console at 48 kHz) uses
//! the same interpolator with a read step of about `in_rate / out_rate`. Going up, the kernel
//! is unchanged: its cutoff is the input's Nyquist frequency. Going down, the kernel is
//! stretched by the ratio so the cutoff moves to the output's Nyquist frequency (no
//! aliasing); it then spans `taps * ratio` input frames, which keeps the same quality and the
//! same group delay in output samples.
//!
//! Coefficients for one output frame are computed once and applied to every channel, and the
//! inner loop runs across the interleaved channels so it auto-vectorises (NEON on the Pi).

const PHASES: usize = 256;

pub struct Interpolator {
    taps: usize,
    /// `(PHASES + 1) * taps` coefficients; row `p` is the kernel for a fractional offset of `p / PHASES`.
    table: Vec<f32>,
    coefs: Vec<f32>,
}

impl Interpolator {
    #[cfg(test)]
    pub fn new(taps: usize) -> Self {
        Self::with_ratio(taps, 1.0)
    }

    /// `ratio` is input frames per output frame (nominal). Above 1 the kernel becomes an
    /// anti-aliasing low-pass at the output's Nyquist frequency.
    pub fn with_ratio(taps: usize, ratio: f64) -> Self {
        assert!(
            taps >= 4 && taps % 2 == 0,
            "taps must be an even number >= 4"
        );
        // Kaiser beta picked per length to minimise the worst-case passband error to 20 kHz.
        let beta = (taps as f64 / 4.0).clamp(3.0, 10.0);
        let stretch = ratio.max(1.0);
        let cutoff = 1.0 / stretch;
        let taps = ((taps as f64 * stretch / 2.0).ceil() as usize) * 2;
        let half = (taps / 2) as f64;
        let i0_beta = bessel_i0(beta);
        let mut table = Vec::with_capacity((PHASES + 1) * taps);
        for p in 0..=PHASES {
            let frac = p as f64 / PHASES as f64;
            let row: Vec<f64> = (0..taps)
                .map(|j| {
                    let tau = (j as f64 - (half - 1.0)) - frac;
                    if tau.abs() >= half {
                        return 0.0;
                    }
                    let arg = std::f64::consts::PI * cutoff * tau;
                    let sinc = if tau == 0.0 { 1.0 } else { arg.sin() / arg };
                    let r = tau / half;
                    sinc * bessel_i0(beta * (1.0 - r * r).max(0.0).sqrt()) / i0_beta
                })
                .collect();
            // Unity DC gain for every phase, otherwise the sweep through phases becomes a
            // (very small) amplitude modulation.
            let sum: f64 = row.iter().sum();
            table.extend(row.iter().map(|c| (c / sum) as f32));
        }
        Self {
            taps,
            table,
            coefs: vec![0.0; taps],
        }
    }

    pub fn taps(&self) -> usize {
        self.taps
    }

    /// Input frames needed before `floor(x)`.
    pub fn pre(&self) -> usize {
        self.taps / 2 - 1
    }

    /// Input frames needed after `floor(x)`.
    pub fn post(&self) -> usize {
        self.taps / 2
    }

    /// Computes one interleaved output frame at fractional position `x`, measured in frames from
    /// the start of `input` (interleaved, `channels` wide). Requires
    /// `floor(x) >= pre()` and `floor(x) + post()` to be inside `input`.
    #[inline]
    pub fn interpolate(&mut self, input: &[f32], channels: usize, x: f64, out: &mut [f32]) {
        let taps = self.taps;
        let i = x.floor();
        let pf = (x - i) * PHASES as f64;
        let p0 = (pf as usize).min(PHASES - 1);
        let a = (pf - p0 as f64) as f32;
        let row0 = &self.table[p0 * taps..][..taps];
        let row1 = &self.table[(p0 + 1) * taps..][..taps];
        for ((c, &c0), &c1) in self.coefs.iter_mut().zip(row0).zip(row1) {
            *c = c0 + a * (c1 - c0);
        }

        let first = i as usize - self.pre();
        let window = &input[first * channels..(first + taps) * channels];
        let out = &mut out[..channels];
        out.fill(0.0);
        for (c, frame) in self.coefs.iter().zip(window.chunks_exact(channels)) {
            for (o, s) in out.iter_mut().zip(frame) {
                *o += c * s;
            }
        }
    }
}

fn bessel_i0(x: f64) -> f64 {
    let mut sum = 1.0;
    let mut term = 1.0;
    let mut k = 1.0;
    while term > 1e-12 * sum {
        term *= (x / (2.0 * k)) * (x / (2.0 * k));
        sum += term;
        k += 1.0;
    }
    sum
}

/// Rounds an f32 sample back to a Dante/X32 sample (24-bit audio left-justified in i32).
#[inline(always)]
pub fn to_sample(v: f32) -> i32 {
    // `as` saturates on overflow, which is the clipping behaviour we want.
    v.round() as i32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn integer_positions_are_transparent() {
        let mut interp = Interpolator::new(32);
        let input: Vec<f32> = (0..64)
            .map(|i| ((i * 7919) % 1000) as f32 - 500.0)
            .collect();
        let mut out = [0.0f32];
        for i in interp.pre()..64 - interp.post() {
            interp.interpolate(&input, 1, i as f64, &mut out);
            assert!(
                (out[0] - input[i]).abs() < 1e-3,
                "position {i}: {} vs {}",
                out[0],
                input[i]
            );
        }
    }

    #[test]
    fn dc_gain_is_unity_at_every_phase() {
        let mut interp = Interpolator::new(32);
        let input = vec![1000.0f32; 64];
        let mut out = [0.0f32];
        for k in 0..100 {
            interp.interpolate(&input, 1, 20.0 + k as f64 / 100.0, &mut out);
            assert!((out[0] - 1000.0).abs() < 1e-2);
        }
    }

    /// 96 kHz in, 48 kHz out: audio passes, content above the new Nyquist frequency does not
    /// fold back into the audio band.
    #[test]
    fn decimation_passes_audio_and_rejects_aliases() {
        let mut interp = Interpolator::with_ratio(32, 2.0);
        assert_eq!(interp.taps(), 64);
        let amp = 1.0e6;
        let tone = |f_hz: f64| -> Vec<f32> {
            (0..1024)
                .map(|n| {
                    (amp * (2.0 * std::f64::consts::PI * f_hz / 96_000.0 * n as f64).sin()) as f32
                })
                .collect()
        };
        let run = |interp: &mut Interpolator, input: &[f32], want: &dyn Fn(f64) -> f64| -> f64 {
            let (mut worst, mut x) = (0.0f64, 100.0);
            let mut o = [0.0f32];
            while x < 900.0 {
                interp.interpolate(input, 1, x, &mut o);
                worst = worst.max((o[0] as f64 - want(x)).abs());
                // Not a whole number, so every filter phase gets used.
                x += 2.137;
            }
            20.0 * (worst / amp).log10()
        };
        let pass = tone(15_000.0);
        let err = run(&mut interp, &pass, &|x| {
            amp * (2.0 * std::f64::consts::PI * 15_000.0 / 96_000.0 * x).sin()
        });
        assert!(err < -70.0, "15 kHz passband error {err:.1} dB");
        // 36 kHz would alias to 12 kHz at 48 kHz.
        let stop = tone(36_000.0);
        let leak = run(&mut interp, &stop, &|_| 0.0);
        assert!(leak < -70.0, "36 kHz leaks at {leak:.1} dB");
    }

    #[test]
    fn sine_is_reconstructed_between_samples() {
        for (taps, max_err_db) in [(16, -40.0), (32, -70.0)] {
            let mut interp = Interpolator::new(taps);
            let channels = 2;
            let f = 15_000.0 / 48_000.0;
            let amp = 1.0e6;
            let input: Vec<f32> = (0..256)
                .flat_map(|n| {
                    let v = amp * (2.0 * std::f64::consts::PI * f * n as f64).sin();
                    [v as f32, -v as f32]
                })
                .collect();
            let mut out = [0.0f32; 2];
            let mut worst: f64 = 0.0;
            let mut x = 64.0;
            while x < 190.0 {
                interp.interpolate(&input, channels, x, &mut out);
                let want = amp * (2.0 * std::f64::consts::PI * f * x).sin();
                worst = worst
                    .max((out[0] as f64 - want).abs())
                    .max((out[1] as f64 + want).abs());
                x += 0.371;
            }
            let err_db = 20.0 * (worst / amp).log10();
            assert!(err_db < max_err_db, "{taps} taps: {err_db:.1} dB");
        }
    }
}
