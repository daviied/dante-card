//! dante-card: a Raspberry Pi 5 as a Dante card for a Behringer X32 (X-USB), with extra Dante
//! devices (USB audio card, Spotify, Bluetooth, a 4-input mixer), its own PTP clock choice and
//! network MIDI. Each part is its own systemd service; the web container talks to the agent.

#[cfg(not(target_os = "linux"))]
compile_error!("dante-card runs on Linux (the Raspberry Pi); build it there or with --target aarch64-unknown-linux-gnu");

mod agent;
mod bluetooth;
mod bridge;
mod cards;
mod devices;
mod midi;
// Shared with inferno-vsc, which uses all of it.
#[allow(dead_code)]
mod midi_net;
mod mixer;
mod mixer_midi;
mod ptp;
#[allow(dead_code)]
mod rtpmidi;
mod settings;
mod tap;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use anyhow::Result;
use clap::{Parser, Subcommand};
use log::info;

#[derive(Parser, Debug)]
#[command(version, about = "Dante card for the Behringer X32 on a Raspberry Pi 5")]
struct Cli {
    #[command(subcommand)]
    command: Cmd,
}

#[derive(Subcommand, Debug)]
enum Cmd {
    /// The X32 Dante device, bridged to the console's X-USB card.
    Bridge,
    /// The extra Dante devices: USB audio card, Spotify, Bluetooth, mixer.
    Devices,
    /// The Dante clock: console, Pi or another Dante leader, auto or manual.
    Ptp,
    /// Network MIDI (RTP-MIDI) for the console's MIDI port.
    Midi,
    /// Settings, status and control for the web container.
    Agent,
    /// List sound cards with their ALSA names and USB ports.
    Cards,
    /// Write the default settings file, unless one exists.
    InitConfig {
        #[arg(long)]
        interface: Option<String>,
    },
}

fn main() -> Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).format_timestamp_millis().init();
    let cli = Cli::parse();
    let running = Arc::new(AtomicBool::new(true));
    match cli.command {
        Cmd::Bridge => {
            spawn_signal_watcher(running.clone());
            bridge::run(running)
        }
        Cmd::Devices => {
            spawn_signal_watcher(running.clone());
            tap::start();
            devices::run(running)
        }
        Cmd::Ptp => {
            spawn_signal_watcher(running.clone());
            ptp::run(running)
        }
        Cmd::Midi => {
            spawn_signal_watcher(running.clone());
            midi::run(running)
        }
        Cmd::Agent => {
            spawn_signal_watcher(running.clone());
            agent::run(running)
        }
        Cmd::Cards => {
            for c in cards::list() {
                let ch = |v: Option<u32>| v.map_or("?".to_owned(), |n| n.to_string());
                let rates: Vec<String> = c.rates.iter().map(|r| format!("{}k", *r as f64 / 1000.0)).collect();
                println!(
                    "hw:{:<12} {:<24} port:{:<8} {} out / {} in  {}{}",
                    c.id,
                    c.name,
                    c.port.as_deref().unwrap_or("-"),
                    ch(c.playback_channels),
                    ch(c.capture_channels),
                    rates.join(", "),
                    if c.midi { "  MIDI" } else { "" }
                );
            }
            Ok(())
        }
        Cmd::InitConfig { interface } => {
            let path = dc_proto::config::CONFIG_PATH;
            if std::path::Path::new(path).exists() {
                println!("{path} already exists; leaving it alone");
                return Ok(());
            }
            let mut cfg = dc_proto::config::Config::default();
            cfg.network.interface = interface;
            std::fs::create_dir_all("/etc/dante-card")?;
            std::fs::write(path, serde_json::to_string_pretty(&cfg)? + "\n")?;
            println!("wrote {path}");
            Ok(())
        }
    }
}

fn spawn_signal_watcher(running: Arc<AtomicBool>) {
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("cannot create tokio runtime");
        rt.block_on(async {
            let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).expect("cannot install SIGTERM handler");
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = term.recv() => {}
            }
        });
        info!("shutting down");
        running.store(false, Ordering::Relaxed);
    });
}
