//! Interleaved, lock-free sample rings shared with Inferno.
//!
//! Inferno addresses these buffers by *media clock position*: ring position `p` holds the
//! sample whose presentation time is `start_time + p` (in samples of the PTP media clock).
//! For RX, Inferno writes received packets into the ring ahead of time (by the Dante
//! latency) and we read them. For TX, we write ahead and Inferno's transmitter reads
//! position `now - start_time` (up to one packet beyond) when it builds packets: this Inferno
//! revision starts its transmitter with a send latency of 0, whatever TX_LATENCY_NS is.

use std::sync::atomic::Ordering;
use std::sync::{Arc, RwLock};

use inferno_aoip::device_server::{AtomicSample, ExternalBufferParameters, Sample};

pub struct SharedRing {
    data: Box<[AtomicSample]>,
    frames: usize,
    channels: usize,
    /// Inferno takes a read lock on this before touching the memory. We never invalidate it;
    /// the ring simply outlives the Inferno device server (see `main`).
    valid: Arc<RwLock<bool>>,
}

impl SharedRing {
    pub fn new(frames: usize, channels: usize) -> Arc<Self> {
        assert!(
            frames.is_power_of_two(),
            "ring length must be a power of two"
        );
        assert!(channels > 0);
        let data = (0..frames * channels)
            .map(|_| AtomicSample::new(0))
            .collect();
        Arc::new(Self {
            data,
            frames,
            channels,
            valid: Arc::new(RwLock::new(true)),
        })
    }

    pub fn channels(&self) -> usize {
        self.channels
    }

    pub fn frames(&self) -> usize {
        self.frames
    }

    /// One strided view per channel, laid out the same way the Inferno ALSA plugin hands
    /// interleaved mmap areas to the library.
    pub fn external_params(&self) -> Vec<ExternalBufferParameters<Sample>> {
        (0..self.channels)
            .map(|ch| unsafe {
                // SAFETY: the pointer stays valid as long as `self` is alive, and `main` keeps
                // the Arc alive until the Inferno thread has been joined.
                ExternalBufferParameters::new(
                    self.data.as_ptr().add(ch),
                    self.data.len() - ch,
                    self.channels,
                    self.valid.clone(),
                    None,
                )
            })
            .collect()
    }

    #[inline(always)]
    fn base(&self, pos: i64) -> usize {
        ((pos as usize) & (self.frames - 1)) * self.channels
    }

    /// Copies `count` frames starting at ring position `pos` into `out` as f32 (interleaved).
    pub fn read_frames(&self, pos: i64, count: usize, out: &mut [f32]) {
        let ch = self.channels;
        debug_assert!(out.len() >= count * ch);
        std::sync::atomic::fence(Ordering::Acquire);
        for f in 0..count {
            let src = &self.data[self.base(pos + f as i64)..][..ch];
            for (o, s) in out[f * ch..(f + 1) * ch].iter_mut().zip(src) {
                *o = s.load(Ordering::Relaxed) as f32;
            }
        }
    }

    /// Copies `count` frames starting at ring position `pos` into `out` unchanged.
    pub fn read_frames_raw(&self, pos: i64, count: usize, out: &mut [Sample]) {
        let ch = self.channels;
        debug_assert!(out.len() >= count * ch);
        std::sync::atomic::fence(Ordering::Acquire);
        for f in 0..count {
            let src = &self.data[self.base(pos + f as i64)..][..ch];
            for (o, s) in out[f * ch..(f + 1) * ch].iter_mut().zip(src) {
                *o = s.load(Ordering::Relaxed);
            }
        }
    }

    /// Writes one interleaved frame at ring position `pos`.
    #[inline]
    pub fn write_frame(&self, pos: i64, frame: &[Sample]) {
        let dst = &self.data[self.base(pos)..][..self.channels];
        for (d, s) in dst.iter().zip(frame) {
            d.store(*s, Ordering::Relaxed);
        }
    }

    pub fn clear(&self) {
        for s in self.data.iter() {
            s.store(0, Ordering::Relaxed);
        }
        self.publish();
    }

    /// Publishes everything written with `write_frame` to the Inferno transmitter thread.
    #[inline]
    pub fn publish(&self) {
        std::sync::atomic::fence(Ordering::Release);
    }
}
