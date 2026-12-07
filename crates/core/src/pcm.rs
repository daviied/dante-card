//! A console's USB audio interface (e.g. the X32's X-USB card), seen from the Pi as a
//! class-compliant ALSA device (the X-USB card is `hw:XUSB`, 32 in / 32 out when set to 32x32).
//! Other class-compliant consoles work the same way; some only offer one rate (an SQ's USB
//! audio runs at 96 kHz), which `pick_rate` finds. So do USB audio adapters (the 3.5mm output),
//! which are often 16-bit.

use alsa::pcm::{Access, Format, HwParams, State, PCM};
use alsa::{Direction, ValueOr};
use anyhow::{bail, Context, Result};
use log::info;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SampleFormat {
    /// 24-bit audio in the top bytes of a 32-bit word, same layout as Inferno's samples.
    S32,
    /// Packed 3-byte samples.
    S24Packed,
    S16,
}

pub struct UsbStream {
    pcm: PCM,
    channels: usize,
    format: SampleFormat,
    period: usize,
    buffer: usize,
    rate: u32,
    bytes: Vec<u8>,
}

/// The rate to run a console at: `fixed` if one is configured, otherwise `preferred` if the
/// card offers it, otherwise the nearest rate it does offer.
pub fn pick_rate(device: &str, fixed: Option<u32>, preferred: u32) -> Result<u32> {
    if let Some(rate) = fixed {
        return Ok(rate);
    }
    let pcm = PCM::new(device, Direction::Playback, false)
        .or_else(|_| PCM::new(device, Direction::Capture, false))
        .with_context(|| format!("cannot open ALSA device '{device}' (is the console connected and its card in USB mode?)"))?;
    nearest_rate(&pcm, device, preferred)
}

fn nearest_rate(pcm: &PCM, device: &str, preferred: u32) -> Result<u32> {
    let hwp = HwParams::any(pcm)?;
    hwp.set_rate_resample(false)?;
    let rate = hwp.set_rate_near(preferred, ValueOr::Nearest)?;
    if rate != preferred {
        info!("{device} does not offer {preferred} Hz; running it at {rate} Hz and converting");
    }
    Ok(rate)
}

pub struct UsbConfig<'a> {
    pub device: &'a str,
    pub rate: u32,
    pub period: usize,
    pub periods: u32,
    /// Take the rate nearest `rate` that the device offers, instead of failing. For devices that
    /// allow only one user at a time (Bluetooth), which cannot be probed first.
    pub nearest: bool,
}

impl UsbStream {
    /// Opens one direction of the card with every channel it offers; routing decides which
    /// of them carry audio.
    pub fn open(cfg: &UsbConfig, dir: Direction) -> Result<Self> {
        let playback = matches!(dir, Direction::Playback);
        let what = if playback { "playback" } else { "capture" };
        let pcm = PCM::new(cfg.device, dir, false)
            .with_context(|| format!("cannot open {what} on ALSA device '{}' (is the console connected and its card in USB mode?)", cfg.device))?;

        let format = {
            let probe = HwParams::any(&pcm)?;
            if probe.test_format(Format::S32LE).is_ok() {
                SampleFormat::S32
            } else if probe.test_format(Format::S243LE).is_ok() {
                SampleFormat::S24Packed
            } else if probe.test_format(Format::S16LE).is_ok() {
                SampleFormat::S16
            } else {
                bail!(
                    "{} {what}: supports none of S32_LE, S24_3LE and S16_LE",
                    cfg.device
                );
            }
        };

        let channels = {
            let hwp = HwParams::any(&pcm)?;
            hwp.set_access(Access::RWInterleaved)?;
            hwp.set_format(match format {
                SampleFormat::S32 => Format::S32LE,
                SampleFormat::S24Packed => Format::S243LE,
                SampleFormat::S16 => Format::S16LE,
            })?;
            hwp.set_rate_resample(false)?;
            if cfg.nearest {
                hwp.set_rate_near(cfg.rate, ValueOr::Nearest)?;
            } else {
                hwp.set_rate(cfg.rate, ValueOr::Nearest).with_context(|| {
                    format!("{} {what}: cannot run at {} Hz", cfg.device, cfg.rate)
                })?;
            }
            // A Bluetooth stream (bluealsa) can report up to 10000 channels before it is set up;
            // it carries stereo.
            let channels = if cfg.nearest {
                hwp.set_channels_near(2)?
            } else {
                let max = hwp.get_channels_max()?;
                hwp.set_channels(max)?;
                max
            };
            hwp.set_period_size_near(cfg.period as alsa::pcm::Frames, ValueOr::Nearest)?;
            hwp.set_periods_near(cfg.periods, ValueOr::Nearest)?;
            pcm.hw_params(&hwp)
                .with_context(|| format!("{} {what}: hardware parameters rejected", cfg.device))?;
            channels as usize
        };

        let (period, buffer, rate) = {
            let cur = pcm.hw_params_current()?;
            (
                cur.get_period_size()? as usize,
                cur.get_buffer_size()? as usize,
                cur.get_rate()?,
            )
        };
        if rate != cfg.rate && !cfg.nearest {
            bail!(
                "{} {what}: card runs at {rate} Hz but {} Hz is configured",
                cfg.device,
                cfg.rate
            );
        }

        {
            let swp = pcm.sw_params_current()?;
            swp.set_avail_min(period as alsa::pcm::Frames)?;
            // Playback starts by itself once the buffer is pre-filled. When playback and capture
            // are linked this starts capture at the same instant.
            swp.set_start_threshold(if playback {
                buffer as alsa::pcm::Frames
            } else {
                1
            })?;
            pcm.sw_params(&swp)?;
        }

        info!("{} {what}: {} channels, {format:?}, {rate} Hz, period {period}, buffer {buffer} frames", cfg.device, channels);
        Ok(Self {
            pcm,
            channels,
            format,
            period,
            buffer,
            rate,
            bytes: Vec::new(),
        })
    }

    pub fn channels(&self) -> usize {
        self.channels
    }

    pub fn rate(&self) -> u32 {
        self.rate
    }

    pub fn period(&self) -> usize {
        self.period
    }

    pub fn buffer(&self) -> usize {
        self.buffer
    }

    /// Playback starts by itself once this many frames are queued (default: the full buffer).
    pub fn set_start_threshold(&self, frames: usize) -> Result<()> {
        let swp = self.pcm.sw_params_current()?;
        swp.set_start_threshold(frames as alsa::pcm::Frames)?;
        self.pcm.sw_params(&swp)?;
        Ok(())
    }

    /// Starts both directions together (same card, same clock).
    pub fn link(&self, other: &UsbStream) -> bool {
        self.pcm.link(&other.pcm).is_ok()
    }

    pub fn prepare(&self) -> alsa::Result<()> {
        if self.pcm.state() != State::Prepared {
            self.pcm.prepare()?;
        }
        Ok(())
    }

    pub fn start(&self) -> alsa::Result<()> {
        self.pcm.start()
    }

    pub fn stop(&self) {
        let _ = self.pcm.drop();
    }

    /// Frames queued in the device (playback) or waiting to be read (capture).
    pub fn delay(&self) -> alsa::Result<i64> {
        Ok(self.pcm.delay()? as i64)
    }

    /// Waits up to `ms` for a period to be ready; false on timeout.
    pub fn wait(&self, ms: u32) -> alsa::Result<bool> {
        self.pcm.wait(Some(ms))
    }

    pub fn avail(&self) -> alsa::Result<i64> {
        Ok(self.pcm.avail_update()? as i64)
    }

    /// Blocking write of interleaved frames.
    pub fn write(&mut self, mut frames: &[i32]) -> alsa::Result<()> {
        let ch = self.channels;
        while !frames.is_empty() {
            let written = match self.format {
                SampleFormat::S32 => unsafe { self.pcm.io_unchecked::<i32>() }.writei(frames)?,
                SampleFormat::S24Packed => {
                    self.bytes.clear();
                    for s in frames {
                        self.bytes.extend_from_slice(&s.to_le_bytes()[1..4]);
                    }
                    self.pcm.io_bytes().writei(&self.bytes)?
                }
                SampleFormat::S16 => {
                    self.bytes.clear();
                    for s in frames {
                        self.bytes.extend_from_slice(&s.to_le_bytes()[2..4]);
                    }
                    self.pcm.io_bytes().writei(&self.bytes)?
                }
            };
            frames = &frames[written * ch..];
        }
        Ok(())
    }

    /// Blocking read of exactly `frames.len() / channels` interleaved frames.
    pub fn read(&mut self, mut frames: &mut [i32]) -> alsa::Result<()> {
        let ch = self.channels;
        while !frames.is_empty() {
            let read = match self.format {
                SampleFormat::S32 => unsafe { self.pcm.io_unchecked::<i32>() }.readi(frames)?,
                SampleFormat::S24Packed => {
                    self.bytes.resize(frames.len() * 3, 0);
                    let n = self.pcm.io_bytes().readi(&mut self.bytes)?;
                    for (s, b) in frames[..n * ch].iter_mut().zip(self.bytes.chunks_exact(3)) {
                        *s = i32::from_le_bytes([0, b[0], b[1], b[2]]);
                    }
                    n
                }
                SampleFormat::S16 => {
                    self.bytes.resize(frames.len() * 2, 0);
                    let n = self.pcm.io_bytes().readi(&mut self.bytes)?;
                    for (s, b) in frames[..n * ch].iter_mut().zip(self.bytes.chunks_exact(2)) {
                        *s = i32::from_le_bytes([0, 0, b[0], b[1]]);
                    }
                    n
                }
            };
            frames = &mut std::mem::take(&mut frames)[read * ch..];
        }
        Ok(())
    }
}
