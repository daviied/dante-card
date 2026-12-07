//! Runs one Inferno Dante device (discovery, Dante Controller protocol, RX/TX flows) on its own
//! thread with a tokio runtime, bound to our shared rings.

use std::collections::BTreeMap;
use std::sync::mpsc;
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context, Result};
use inferno_aoip::device_server::{Clock, DeviceServer, RealTimeClockReceiver, Settings};
use log::{info, warn};
use tokio::sync::oneshot;

use crate::media::MediaTime;
use crate::ring::SharedRing;

const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(3);
/// First port of the block for process ID 1; process `p` uses `BASE_PORT + 10 * (p - 1)`.
pub const BASE_PORT: u16 = 14440;

/// Process IDs of the Pi's Dante devices. 2 (port 14450) is skipped: the Sound-PC's
/// inferno-vsc uses that port and a Pi device there did not show in Dante Controller.
pub const PID_BRIDGE: u16 = 0;
pub const PID_USB_AUDIO: u16 = 1;
pub const PID_SPOTIFY: u16 = 3;
pub const PID_MIXER: u16 = 4;
/// Bluetooth slot `n` uses process `PID_BT_FIRST + n` (ports 14600 + 10n).
pub const PID_BT_FIRST: u16 = 17;
pub const BT_SLOTS: u16 = 8;

pub fn port_of(process_id: u16) -> u16 {
    BASE_PORT + 10 * (process_id - 1)
}

#[derive(Clone, Debug, PartialEq)]
pub struct DanteConfig {
    pub name: String,
    /// Shown in Dante Controller's device info.
    pub model: String,
    pub bind: Option<String>,
    pub sample_rate: u32,
    pub rx_channels: usize,
    pub tx_channels: usize,
    pub latency_ns: u32,
    /// 0 = the main device on the standard ports; others need a unique ID and port block.
    pub process_id: u16,
}

impl DanteConfig {
    pub fn latency_samples(&self) -> f64 {
        self.latency_ns as f64 * self.sample_rate as f64 / 1e9
    }
}

pub struct Inferno {
    thread: Option<JoinHandle<()>>,
    shutdown: Option<oneshot::Sender<()>>,
    rx_start: Option<oneshot::Sender<Clock>>,
    tx_start: Option<oneshot::Sender<Clock>>,
    /// The rings must outlive the Inferno threads that touch them.
    _rings: (Option<Arc<SharedRing>>, Option<Arc<SharedRing>>),
}

impl Inferno {
    /// Starts the device; `clocks` media clock receivers come back, one per thread that needs
    /// the clock.
    pub fn start(
        cfg: &DanteConfig,
        rx: Option<Arc<SharedRing>>,
        tx: Option<Arc<SharedRing>>,
        clocks: usize,
    ) -> Result<(Self, Vec<RealTimeClockReceiver>)> {
        let mut config = BTreeMap::new();
        config.insert("NAME".to_owned(), cfg.name.clone());
        config.insert("SAMPLE_RATE".to_owned(), cfg.sample_rate.to_string());
        // Inferno also uses TX_LATENCY_NS as the minimum latency for its own subscriptions.
        config.insert("RX_LATENCY_NS".to_owned(), cfg.latency_ns.to_string());
        config.insert("TX_LATENCY_NS".to_owned(), cfg.latency_ns.to_string());
        config.insert("RX_CHANNELS".to_owned(), cfg.rx_channels.to_string());
        config.insert("TX_CHANNELS".to_owned(), cfg.tx_channels.to_string());
        if let Some(bind) = &cfg.bind {
            config.insert("BIND_IP".to_owned(), bind.clone());
        }
        if cfg.process_id != 0 {
            config.insert("PROCESS_ID".to_owned(), cfg.process_id.to_string());
            config.insert("ALT_PORT".to_owned(), port_of(cfg.process_id).to_string());
        }
        let mut settings = Settings::new(&cfg.model, "dante-card", None, &config);
        settings.make_rx_channels(cfg.rx_channels);
        settings.make_tx_channels(cfg.tx_channels);

        let rx_buffers = rx.as_ref().map(|r| r.external_params());
        let tx_buffers = tx.as_ref().map(|r| r.external_params());
        let (clock_tx, clock_rx) = mpsc::channel();
        let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
        let (rx_start_tx, rx_start_rx) = oneshot::channel::<Clock>();
        let (tx_start_tx, tx_start_rx) = oneshot::channel::<Clock>();

        let thread = std::thread::Builder::new()
            .name(format!("inferno-{}", cfg.process_id))
            .spawn(move || {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("cannot create tokio runtime");
                rt.block_on(async move {
                    let mut server = DeviceServer::start(settings).await;
                    info!(
                        "Dante device \"{}\" is on the network ({} RX / {} TX channels)",
                        server.self_info.friendly_hostname,
                        server.self_info.rx_channels.len(),
                        server.self_info.tx_channels.len()
                    );
                    let _ = clock_tx.send(
                        (0..clocks.max(1))
                            .map(|_| server.get_realtime_clock_receiver())
                            .collect::<Vec<_>>(),
                    );
                    if let Some(buffers) = rx_buffers {
                        server
                            .receive_to_external_buffer(
                                buffers,
                                rx_start_rx,
                                Default::default(),
                                None,
                            )
                            .await;
                    }
                    if let Some(buffers) = tx_buffers {
                        server
                            .transmit_from_external_buffer(
                                buffers,
                                tx_start_rx,
                                Default::default(),
                                None,
                            )
                            .await;
                    }
                    let _ = shutdown_rx.await;
                    server.shutdown().await;
                });
            })
            .context("cannot spawn Inferno thread")?;

        let clock = clock_rx
            .recv_timeout(Duration::from_secs(30))
            .map_err(|_| anyhow!("Inferno device server failed to start (is the network up?)"))?;
        Ok((
            Self {
                thread: Some(thread),
                shutdown: Some(shutdown_tx),
                rx_start: Some(rx_start_tx),
                tx_start: Some(tx_start_tx),
                _rings: (rx, tx),
            },
            clock,
        ))
    }

    /// Tells Inferno which media clock sample is ring position 0.
    pub fn set_start_time(&mut self, start: Clock) {
        for sender in [self.rx_start.take(), self.tx_start.take()]
            .into_iter()
            .flatten()
        {
            let _ = sender.send(start);
        }
    }

    /// Waits for the PTP clock, then starts the flows at the current media time and returns
    /// that start (give it to the other `MediaTime`s with `set_start`). None if `stop` turned
    /// true first.
    pub fn wait_and_start(
        &mut self,
        media: &mut MediaTime,
        stop: &dyn Fn() -> bool,
        name: &str,
    ) -> Option<u64> {
        let mut hint = Instant::now() + Duration::from_secs(10);
        while !stop() {
            if let Some(start) = media.now_samples() {
                media.set_start(start);
                self.set_start_time(start as Clock);
                return Some(start);
            }
            if Instant::now() > hint {
                warn!("\"{name}\": still waiting for the PTP clock (is dante-card-ptp running?)");
                hint += Duration::from_secs(30);
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        None
    }

    pub fn shutdown(mut self) {
        // Dropping unused start senders releases flows still waiting for a start time.
        self.rx_start.take();
        self.tx_start.take();
        if let Some(s) = self.shutdown.take() {
            let _ = s.send(());
        }
        if let Some(t) = self.thread.take() {
            let deadline = Instant::now() + SHUTDOWN_TIMEOUT;
            while !t.is_finished() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(20));
            }
            if t.is_finished() {
                let _ = t.join();
            } else {
                // Its threads may still touch the rings, so they must not be freed: end the
                // process (systemd restarts it) rather than hang.
                warn!("Inferno did not shut down within {SHUTDOWN_TIMEOUT:?}; exiting");
                std::process::exit(0);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn port_blocks_do_not_overlap() {
        assert_eq!(port_of(PID_USB_AUDIO), 14440);
        assert_eq!(port_of(PID_SPOTIFY), 14460);
        assert_eq!(port_of(PID_MIXER), 14470);
        assert_eq!(port_of(PID_BT_FIRST), 14600);
        assert!(port_of(PID_MIXER) + 10 <= port_of(PID_BT_FIRST));
    }
}
