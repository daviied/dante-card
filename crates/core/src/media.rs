//! The PTP media clock as Inferno sees it, as a sample position.

use inferno_aoip::device_server::{MediaClock, RealTimeClockReceiver};

pub struct MediaTime {
    clock: MediaClock,
    receiver: RealTimeClockReceiver,
    rate: i128,
    start_scaled: i128,
}

impl MediaTime {
    pub fn new(receiver: RealTimeClockReceiver, rate: u32) -> Self {
        Self {
            clock: MediaClock::new(false),
            receiver,
            rate: rate as i128,
            start_scaled: 0,
        }
    }

    fn refresh(&mut self) {
        if self.receiver.update() {
            if let Some(overlay) = self.receiver.get() {
                self.clock.update_overlay(*overlay);
            }
        }
    }

    /// Absolute media clock in samples, once the PTP service has delivered a clock.
    pub fn now_samples(&mut self) -> Option<u64> {
        self.refresh();
        self.clock.now_in_timebase(self.rate as u64)
    }

    pub fn set_start(&mut self, start: u64) {
        self.start_scaled = start as i128 * 1_000_000_000;
    }

    /// Position relative to the start time, with sub-sample precision.
    pub fn now_rel(&mut self) -> Option<f64> {
        self.refresh();
        let ns = self.clock.now_ns()? as i128;
        Some((ns * self.rate - self.start_scaled) as f64 / 1e9)
    }
}
