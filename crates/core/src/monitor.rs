//! Live numbers written by realtime threads (relaxed atomics only) and read by status threads.

use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{json, Value};

#[derive(Default)]
pub struct AtomicF64(AtomicU64);

impl AtomicF64 {
    pub fn new(v: f64) -> Self {
        Self(AtomicU64::new(v.to_bits()))
    }

    pub fn load(&self) -> f64 {
        f64::from_bits(self.0.load(Ordering::Relaxed))
    }

    pub fn store(&self, v: f64) {
        self.0.store(v.to_bits(), Ordering::Relaxed);
    }

    /// Single writer only; the reader resets with `take`.
    pub fn store_max(&self, v: f64) {
        if v > self.load() {
            self.store(v);
        }
    }

    pub fn take(&self) -> f64 {
        f64::from_bits(self.0.swap(0, Ordering::Relaxed))
    }
}

/// One resampled direction.
#[derive(Default)]
pub struct PathMonitor {
    ppm: AtomicF64,
    err: AtomicF64,
    max_err: AtomicF64,
    resyncs: AtomicU64,
}

impl PathMonitor {
    #[inline]
    pub fn update(&self, correction: f64, filtered_err: f64, abs_err: f64) {
        self.ppm.store(correction * 1e6);
        self.err.store(filtered_err);
        self.max_err.store_max(abs_err);
    }

    pub fn resync(&self) {
        self.resyncs.fetch_add(1, Ordering::Relaxed);
    }

    /// Rate correction now, in ppm (positive = the device is slow against the media clock).
    pub fn ppm(&self) -> f64 {
        self.ppm.load()
    }

    /// Resets the maximum error.
    pub fn snapshot(&self) -> Value {
        json!({
            "ppm": self.ppm.load(),
            "err": self.err.load(),
            "max_err": self.max_err.take(),
            "resyncs": self.resyncs.load(Ordering::Relaxed),
        })
    }
}

/// Peak level meters for a few channels.
pub struct Peaks(Vec<std::sync::atomic::AtomicU32>);

impl Peaks {
    pub fn new(channels: usize) -> Self {
        Self((0..channels).map(|_| Default::default()).collect())
    }

    /// Raises the per-channel peaks to this block's (interleaved, `ch` wide).
    pub fn note(&self, samples: &[i32], ch: usize) {
        let n = self.0.len().min(ch);
        if n == 0 {
            return;
        }
        let mut m = [0u32; 8];
        for frame in samples.chunks_exact(ch) {
            for (c, s) in frame.iter().take(n.min(8)).enumerate() {
                m[c] = m[c].max(s.unsigned_abs());
            }
        }
        for (p, v) in self.0.iter().zip(m) {
            p.fetch_max(v, Ordering::Relaxed);
        }
    }

    /// dBFS per channel since the last call.
    pub fn take_db(&self) -> Vec<f64> {
        self.0
            .iter()
            .map(|p| peak_db(p.swap(0, Ordering::Relaxed)))
            .collect()
    }
}

/// Peak level in dBFS (0.1 dB steps), -120 for silence.
pub fn peak_db(p: u32) -> f64 {
    if p == 0 {
        -120.0
    } else {
        (20.0 * (p as f64 / 2147483648.0).log10() * 10.0).round() / 10.0
    }
}

/// dB to linear gain; at or below `mute_db` it is 0.
pub fn gain_of(db: f64, mute_db: f64) -> f64 {
    if db <= mute_db {
        0.0
    } else {
        10f64.powf(db / 20.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn peaks_and_gain() {
        let p = Peaks::new(2);
        p.note(&[1 << 30, -(1 << 29), 0, 0], 2);
        let db = p.take_db();
        assert!((db[0] + 6.0).abs() < 0.1 && (db[1] + 12.0).abs() < 0.1);
        assert_eq!(p.take_db(), [-120.0, -120.0]);
        assert_eq!(gain_of(-90.0, -90.0), 0.0);
        assert!((gain_of(-20.0, -90.0) - 0.1).abs() < 1e-12);
    }
}
