//! Clock-drift control loop.
//!
//! Each direction measures a phase error (in samples) between where its resampler is and
//! where the PTP media clock says it should be, and this PI loop turns that into a small
//! relative rate correction `u` (e.g. 80e-6 = 80 ppm). A low-pass on the error plus a narrow
//! loop bandwidth keeps USB timing noise from turning into pitch jitter; a wider bandwidth for
//! the first seconds makes the initial lock fast.

pub struct DriftLoop {
    fs: f64,
    dt: f64,
    alpha: f64,
    kp: f64,
    ki: f64,
    target_bw_hz: f64,
    acquire_left_s: f64,
    error_lp: f64,
    integral: f64,
    u: f64,
    limit: f64,
}

const ACQUIRE_BW_HZ: f64 = 1.0;
const ACQUIRE_SECONDS: f64 = 3.0;
const ERROR_LP_SECONDS: f64 = 0.05;
/// Crystals are specified at +-50 ppm; anything far beyond that means something is broken.
const LIMIT: f64 = 1000e-6;

impl DriftLoop {
    /// `sample_rate` is the rate the error is counted at (the reference side's samples);
    /// `update_interval_s` is the time between `update` calls.
    pub fn new(sample_rate: f64, update_interval_s: f64, bw_hz: f64) -> Self {
        let dt = update_interval_s;
        let mut s = Self {
            fs: sample_rate,
            dt,
            alpha: 1.0 - (-dt / ERROR_LP_SECONDS).exp(),
            kp: 0.0,
            ki: 0.0,
            target_bw_hz: bw_hz,
            acquire_left_s: ACQUIRE_SECONDS,
            error_lp: 0.0,
            integral: 0.0,
            u: 0.0,
            limit: LIMIT,
        };
        s.set_bandwidth(ACQUIRE_BW_HZ.max(bw_hz));
        s
    }

    /// Critically damped PI: closed-loop poles at `-2*pi*bw`.
    fn set_bandwidth(&mut self, bw_hz: f64) {
        let wn = 2.0 * std::f64::consts::PI * bw_hz;
        let (kp, ki) = (2.0 * wn / self.fs, wn * wn / self.fs);
        // Bumpless transfer: keep the current output when the gains change.
        if self.ki != 0.0 {
            self.integral = (self.u - kp * self.error_lp) / ki;
        }
        self.kp = kp;
        self.ki = ki;
    }

    /// Feeds one error measurement (samples; positive = we are behind and must speed up) and
    /// returns the relative rate correction.
    pub fn update(&mut self, error: f64) -> f64 {
        if self.acquire_left_s > 0.0 {
            self.acquire_left_s -= self.dt;
            if self.acquire_left_s <= 0.0 {
                self.set_bandwidth(self.target_bw_hz);
            }
        }
        self.error_lp += self.alpha * (error - self.error_lp);
        let unclamped =
            self.kp * self.error_lp + self.ki * (self.integral + self.error_lp * self.dt);
        // Anti-windup: only integrate while the output is not saturated.
        if unclamped.abs() < self.limit {
            self.integral += self.error_lp * self.dt;
        }
        self.u = (self.kp * self.error_lp + self.ki * self.integral).clamp(-self.limit, self.limit);
        self.u
    }

    /// Call after a hard re-sync of the position: the filtered error is stale, but the learned
    /// frequency offset (integral) is still right.
    pub fn reset_error(&mut self) {
        self.error_lp = 0.0;
        if self.ki != 0.0 {
            self.integral = self.u / self.ki;
        }
    }

    pub fn correction(&self) -> f64 {
        self.u
    }

    pub fn filtered_error(&self) -> f64 {
        self.error_lp
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Simulates a clock that runs `ppm` fast relative to ours, with +-3 samples of measurement
    /// noise (USB frame timing), and checks the loop learns the offset and holds phase.
    #[test]
    fn locks_to_constant_drift() {
        let (fs, n) = (48_000.0, 32usize);
        for ppm in [-120.0, -15.0, 0.0, 47.0, 120.0] {
            let mut lp = DriftLoop::new(fs, n as f64 / fs, 0.1);
            let mut seed = 12345u32;
            let mut noise = || {
                seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
                ((seed >> 8) as f64 / (1u32 << 24) as f64 - 0.5) * 6.0
            };
            let mut error = 0.0;
            let mut worst_late = 0.0f64;
            let steps = (40.0 * fs / n as f64) as usize;
            for k in 0..steps {
                error += (ppm * 1e-6 - lp.correction()) * n as f64;
                lp.update(error + noise());
                if k > steps / 2 {
                    worst_late = worst_late.max(error.abs());
                }
            }
            assert!(
                (lp.correction() * 1e6 - ppm).abs() < 20.0,
                "ppm {ppm}: got {}",
                lp.correction() * 1e6
            );
            assert!(worst_late < 1.0, "ppm {ppm}: phase error {worst_late}");
        }
    }
}
