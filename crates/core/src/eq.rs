//! Graphic EQ on a stereo pair: one peaking filter (RBJ Audio EQ Cookbook) per band, in series.
//! It does no work while it is off or flat, and it crossfades over one block when it turns on
//! or off, so the change does not click.

use std::f64::consts::PI;

use dc_proto::config::{eq_freqs, EQ_BANDS};

#[derive(Clone, Copy)]
struct Coef {
    b0: f64,
    b1: f64,
    b2: f64,
    a1: f64,
    a2: f64,
}

const FLAT: Coef = Coef {
    b0: 1.0,
    b1: 0.0,
    b2: 0.0,
    a1: 0.0,
    a2: 0.0,
};

fn peaking(rate: f64, freq: f64, q: f64, db: f64) -> Coef {
    if db == 0.0 {
        return FLAT;
    }
    let a = 10f64.powf(db / 40.0);
    let (s, c) = (2.0 * PI * freq.min(rate * 0.45) / rate).sin_cos();
    let alpha = s / (2.0 * q);
    let a0 = 1.0 + alpha / a;
    Coef {
        b0: (1.0 + alpha * a) / a0,
        b1: -2.0 * c / a0,
        b2: (1.0 - alpha * a) / a0,
        a1: -2.0 * c / a0,
        a2: (1.0 - alpha / a) / a0,
    }
}

pub struct GraphicEq {
    rate: f64,
    q: f64,
    freqs: [f64; EQ_BANDS],
    on: bool,
    gains: [f64; EQ_BANDS],
    coef: [Coef; EQ_BANDS],
    /// Per band and channel: x[n-1], x[n-2], y[n-1], y[n-2].
    state: [[[f64; 4]; 2]; EQ_BANDS],
    /// The last two input samples per channel, to start the filters without a jump.
    last: [[f64; 2]; 2],
    /// The filters ran in the last block.
    active: bool,
}

impl GraphicEq {
    pub fn new(rate: u32) -> Self {
        let freqs = eq_freqs();
        // Each band is as wide as the step to the next one.
        let n = (freqs[1] / freqs[0]).log2();
        let q = 2f64.powf(n / 2.0) / (2f64.powf(n) - 1.0);
        Self {
            rate: rate as f64,
            q,
            freqs,
            on: false,
            gains: [0.0; EQ_BANDS],
            coef: [FLAT; EQ_BANDS],
            state: [[[0.0; 4]; 2]; EQ_BANDS],
            last: [[0.0; 2]; 2],
            active: false,
        }
    }

    pub fn set(&mut self, on: bool, gains: &[f64; EQ_BANDS]) {
        for b in 0..EQ_BANDS {
            if gains[b] != self.gains[b] {
                self.coef[b] = peaking(self.rate, self.freqs[b], self.q, gains[b]);
            }
        }
        self.gains = *gains;
        self.on = on;
    }

    fn wanted(&self) -> bool {
        self.on && self.gains.iter().any(|g| *g != 0.0)
    }

    /// Filters `buf` (stereo, interleaved) in place.
    pub fn process(&mut self, buf: &mut [f32]) {
        let frames = buf.len() / 2;
        if frames == 0 {
            return;
        }
        let want = self.wanted();
        if !want && !self.active {
            for ch in 0..2 {
                let x1 = buf[2 * (frames - 1) + ch] as f64;
                let x2 = if frames > 1 {
                    buf[2 * (frames - 2) + ch] as f64
                } else {
                    self.last[ch][0]
                };
                self.last[ch] = [x1, x2];
            }
            return;
        }
        if want && !self.active {
            // A flat filter's history is the input's history.
            for band in &mut self.state {
                for ch in 0..2 {
                    let [x1, x2] = self.last[ch];
                    band[ch] = [x1, x2, x1, x2];
                }
            }
        }
        let fade = want != self.active;
        for f in 0..frames {
            let x = [buf[2 * f] as f64, buf[2 * f + 1] as f64];
            let mut y = x;
            for (c, s) in self.coef.iter().zip(self.state.iter_mut()) {
                // Both channels together: two independent chains for the CPU.
                for ch in 0..2 {
                    let s = &mut s[ch];
                    let o = c.b0 * y[ch] + c.b1 * s[0] + c.b2 * s[1] - c.a1 * s[2] - c.a2 * s[3];
                    *s = [y[ch], s[0], o, s[2]];
                    y[ch] = o;
                }
            }
            for ch in 0..2 {
                let out = if fade {
                    let t = (f + 1) as f64 / frames as f64;
                    let w = if want { t } else { 1.0 - t };
                    x[ch] + (y[ch] - x[ch]) * w
                } else {
                    y[ch]
                };
                buf[2 * f + ch] = out as f32;
                self.last[ch] = [x[ch], self.last[ch][0]];
            }
        }
        self.active = want;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Gain in dB of a sine at `freq` after the EQ settles.
    fn gain_at(eq: &mut GraphicEq, freq: f64) -> f64 {
        let n = 48_000;
        let mut buf: Vec<f32> = (0..n)
            .flat_map(|i| {
                let v = (2.0 * PI * freq * i as f64 / 48_000.0).sin() as f32;
                [v, v]
            })
            .collect();
        for block in buf.chunks_mut(96) {
            eq.process(block);
        }
        let peak = buf[n..].iter().step_by(2).fold(0f32, |m, v| m.max(v.abs()));
        20.0 * (peak as f64).log10()
    }

    #[test]
    fn flat_is_transparent_and_bands_boost_and_cut() {
        let mut eq = GraphicEq::new(48_000);
        let freqs = eq_freqs();
        assert!(gain_at(&mut eq, 1000.0).abs() < 1e-6);
        let mut g = [0.0; EQ_BANDS];
        g[12] = 12.0;
        g[4] = -12.0;
        eq.set(true, &g);
        assert!(
            (gain_at(&mut eq, freqs[12]) - 12.0).abs() < 0.5,
            "{}",
            gain_at(&mut eq, freqs[12])
        );
        assert!(
            (gain_at(&mut eq, freqs[4]) + 12.0).abs() < 0.5,
            "{}",
            gain_at(&mut eq, freqs[4])
        );
        // Four bands away: little change.
        assert!(
            gain_at(&mut eq, freqs[16]).abs() < 1.0,
            "{}",
            gain_at(&mut eq, freqs[16])
        );
        // Off: the input again.
        eq.set(false, &g);
        assert!(gain_at(&mut eq, freqs[12]).abs() < 1e-6);
    }

    #[test]
    fn turning_on_does_not_jump() {
        let mut eq = GraphicEq::new(48_000);
        let mut g = [0.0; EQ_BANDS];
        g[0] = 6.0;
        let mut buf: Vec<f32> = (0..9600)
            .flat_map(|i| {
                let v = (2.0 * PI * 1000.0 * i as f64 / 48_000.0).sin() as f32;
                [v, v]
            })
            .collect();
        for (k, block) in buf.chunks_mut(96).enumerate() {
            if k == 50 {
                eq.set(true, &g);
            }
            eq.process(block);
        }
        let step = buf
            .windows(3)
            .step_by(2)
            .map(|w| (w[2] - w[0]).abs())
            .fold(0f32, f32::max);
        // A 1 kHz full-scale sine moves at most 0.131 per sample.
        assert!(step < 0.15, "{step}");
    }
}
