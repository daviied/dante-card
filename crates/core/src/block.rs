//! Media-clocked block scheduling for a DSP engine that reads a Dante RX ring and writes a
//! Dante TX ring (taken from the dante-card mixer loop, made reusable for x32-remote-mixer).
//!
//! The PTP media clock is the audio clock. Every poll, all whole blocks whose input is final
//! (`pos + block <= now`) are handed out in order. Output for input block `pos` goes to ring
//! position `pos + delay`; `delay` must cover the DSP time plus one Dante packet.

use crate::ring::SharedRing;

/// Full scale of a ring sample (24-bit audio left-justified in i32).
pub const FULL_SCALE: f32 = 2_147_483_648.0;

pub struct BlockClock {
    block: i64,
    delay: i64,
    /// Next input position; None before the first block or after a stall.
    next: Option<i64>,
    /// A gap longer than this is a stall: restart from now.
    max_gap: i64,
    /// Blocks written later than the transmitter needs them.
    pub late: u64,
    /// Restarts after a stall (or the first start).
    pub resyncs: u64,
}

/// One block to process: input at ring position `pos`, output at `pos + delay`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Due {
    pub pos: i64,
    pub out_pos: i64,
    /// The first block after a (re)start: clear the TX ring first.
    pub restart: bool,
}

impl BlockClock {
    pub fn new(block: usize, delay: usize, ring_frames: usize) -> Self {
        Self {
            block: block as i64,
            delay: delay as i64,
            next: None,
            max_gap: (ring_frames / 4) as i64,
            late: 0,
            resyncs: 0,
        }
    }

    pub fn delay(&self) -> i64 {
        self.delay
    }

    /// Next due block at media position `now` (samples since the start), if any.
    /// `packet` = frames per Dante packet (the transmitter reads up to one packet ahead).
    pub fn next_due(&mut self, now: f64, packet: i64) -> Option<Due> {
        let final_end = now.floor() as i64;
        let (pos, restart) = match self.next {
            Some(p) if final_end - p < self.max_gap && p <= final_end => (p, false),
            _ => {
                self.resyncs += 1;
                (final_end - self.block, true)
            }
        };
        if pos + self.block > final_end {
            self.next = Some(pos);
            return None;
        }
        if pos + self.delay < now as i64 + packet {
            self.late += 1;
        }
        self.next = Some(pos + self.block);
        Some(Due {
            pos,
            out_pos: pos + self.delay,
            restart,
        })
    }

    /// Forget the position (stream stopped): the next poll restarts from now.
    pub fn reset(&mut self) {
        self.next = None;
    }
}

/// Reads `frames` frames at `pos` into planar f32 (`out[c * frames + f]`, full scale = 1.0).
/// `raw` is scratch of at least `frames * ring.channels()`.
pub fn read_planar(ring: &SharedRing, pos: i64, frames: usize, raw: &mut [i32], out: &mut [f32]) {
    let ch = ring.channels();
    ring.read_frames_raw(pos, frames, raw);
    let k = 1.0 / FULL_SCALE;
    for c in 0..ch.min(out.len() / frames) {
        let dst = &mut out[c * frames..(c + 1) * frames];
        for (f, d) in dst.iter_mut().enumerate() {
            *d = raw[f * ch + c] as f32 * k;
        }
    }
}

/// Writes planar f32 (full scale = 1.0, clipped) as `frames` frames at `pos`, then publishes.
/// `frame` is scratch of at least `ring.channels()`. Ring channels without input get silence.
pub fn write_planar(ring: &SharedRing, pos: i64, frames: usize, inp: &[f32], frame: &mut [i32]) {
    let ch = ring.channels();
    let n = (inp.len() / frames).min(ch);
    for f in 0..frames {
        for (c, s) in frame[..ch].iter_mut().enumerate() {
            *s = if c < n {
                (inp[c * frames + f].clamp(-1.0, 1.0) * (FULL_SCALE - 256.0)) as i32
            } else {
                0
            };
        }
        ring.write_frame(pos + f as i64, &frame[..ch]);
    }
    ring.publish();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_follow_the_clock() {
        let mut c = BlockClock::new(64, 256, 1 << 16);
        let d = c.next_due(1000.0, 48).unwrap();
        assert_eq!((d.pos, d.out_pos, d.restart), (936, 1192, true));
        assert_eq!(c.next_due(1010.0, 48), None);
        let d = c.next_due(1100.0, 48).unwrap();
        assert_eq!((d.pos, d.restart), (1000, false));
        assert_eq!(c.next_due(1100.0, 48), None);
        // A stall longer than a quarter ring restarts from now.
        let d = c.next_due(100_000.0, 48).unwrap();
        assert!(d.restart);
        assert_eq!(c.resyncs, 2);
    }

    #[test]
    fn planar_round_trip() {
        let r = SharedRing::new(256, 2);
        let x: Vec<f32> = (0..2 * 16).map(|i| (i as f32 - 16.0) / 20.0).collect();
        let mut frame = vec![0; 2];
        write_planar(&r, 10, 16, &x, &mut frame);
        let (mut raw, mut y) = (vec![0; 32], vec![0.0; 32]);
        read_planar(&r, 10, 16, &mut raw, &mut y);
        for (a, b) in x.iter().zip(&y) {
            assert!((a - b).abs() < 1e-6);
        }
    }
}
