//! dante-card-web: the Dante Card's web app (Dante Controller, routing presets, card settings)
//! and its OSC server for Home Assistant and Companion. Runs in Docker next to the native
//! services and talks to them through the agent socket.

mod agent_client;
mod arc;
mod auth;
mod hub;
mod osc;
mod web;

use anyhow::{Context, Result};
use clap::Parser;
use std::net::{IpAddr, SocketAddr, ToSocketAddrs};
use std::path::PathBuf;
use std::sync::Arc;

/// Dante Card web app and OSC server.
#[derive(Parser)]
#[command(version)]
struct Args {
  /// HTTP listen address. Put a TLS reverse proxy (nginx) in front of it for the internet.
  #[arg(long, env = "DANTE_CARD_HTTP", default_value = "0.0.0.0:8080")]
  http: SocketAddr,
  /// OSC (UDP) listen address, or "off".
  #[arg(long, env = "DANTE_CARD_OSC", default_value = "0.0.0.0:9000")]
  osc: String,
  /// Only take OSC from these IP addresses (comma-separated; empty = any).
  #[arg(long = "osc-allow", env = "DANTE_CARD_OSC_ALLOW", value_delimiter = ',')]
  osc_allow: Vec<String>,
  /// Where presets, saved devices and login sessions are kept.
  #[arg(long, env = "DANTE_CARD_DATA_DIR", default_value = "/data")]
  data_dir: PathBuf,
  /// Devices to poll even if mDNS does not find them, as IP or IP:PORT (comma-separated).
  #[arg(long = "device", env = "DANTE_CARD_DEVICES", value_delimiter = ',')]
  devices: Vec<String>,
  /// Extra host names the web app may be opened under, e.g. the reverse proxy's domain
  /// (comma-separated; "*" allows any).
  #[arg(long = "allow-host", env = "DANTE_CARD_ALLOW_HOSTS", value_delimiter = ',')]
  allow_hosts: Vec<String>,
  /// Password for the web app. Required.
  #[arg(long, env = "DANTE_CARD_PASSWORD", hide_env_values = true)]
  password: Option<String>,
}

pub fn parse_device_addr(s: &str) -> Result<SocketAddr> {
  let s = s.trim();
  if let Ok(ip) = s.parse::<IpAddr>() {
    return Ok(SocketAddr::new(ip, arc::DEFAULT_PORT));
  }
  if let Ok(a) = s.parse::<SocketAddr>() {
    return Ok(a);
  }
  let with_port = if s.contains(':') { s.to_string() } else { format!("{s}:{}", arc::DEFAULT_PORT) };
  with_port
    .to_socket_addrs()
    .ok()
    .and_then(|mut a| a.find(|a| a.is_ipv4()))
    .with_context(|| format!("not an address: {s}"))
}

/// Writes a file only the owner can read (session tokens).
pub fn write_private(path: &std::path::Path, contents: &[u8]) -> std::io::Result<()> {
  let tmp = path.with_extension("tmp");
  {
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(&tmp)?.write_all(contents)?;
  }
  std::fs::rename(&tmp, path)
}

/// Routing-preset buttons on the mixer's MIDI controller: the devices service records the last
/// press; this applies it. The first answer only sets the starting point.
fn start_midi_presets(hub: Arc<hub::Hub>) {
  std::thread::spawn(move || {
    let mut last: Option<u64> = None;
    loop {
      std::thread::sleep(std::time::Duration::from_millis(250));
      let Ok(ev) = agent_client::call(&dc_proto::agent::Request::MidiEvent) else { continue };
      let seq = ev["seq"].as_u64().unwrap_or(0);
      let first = last.is_none();
      if last.is_some_and(|l| seq <= l) {
        continue;
      }
      last = Some(seq);
      if first || ev["kind"] != "route_preset" {
        continue;
      }
      let key = ev["name"].as_str().unwrap_or_default();
      match hub.preset_name(key).and_then(|name| hub.apply_preset(&name).map(|errs| (name, errs))) {
        Ok((name, errs)) if errs.is_empty() => log::info!("MIDI: routing preset \"{name}\" recalled"),
        Ok((name, errs)) => log::warn!("MIDI: routing preset \"{name}\": {}", errs.join("; ")),
        Err(e) => log::warn!("MIDI: routing preset \"{key}\": {e:#}"),
      }
    }
  });
}

/// Replies go out at once. Without TCP_NODELAY (which accepted sockets take from the listener
/// on Linux) the end of each API reply waits for the browser's delayed ACK, about 70 ms.
#[cfg(unix)]
fn no_delay(l: &std::net::TcpListener) {
  use std::os::fd::AsRawFd;
  let on: libc::c_int = 1;
  // SAFETY: a valid socket and a c_int option of the size given.
  let r = unsafe {
    libc::setsockopt(
      l.as_raw_fd(),
      libc::IPPROTO_TCP,
      libc::TCP_NODELAY,
      (&on as *const libc::c_int).cast(),
      std::mem::size_of::<libc::c_int>() as libc::socklen_t,
    )
  };
  if r != 0 {
    log::warn!("TCP_NODELAY: {}", std::io::Error::last_os_error());
  }
}

#[cfg(not(unix))]
fn no_delay(_: &std::net::TcpListener) {}

fn main() -> Result<()> {
  env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info,mdns_sd=warn")).init();
  let args = Args::parse();
  std::fs::create_dir_all(&args.data_dir).with_context(|| format!("creating {}", args.data_dir.display()))?;

  let password = args
    .password
    .filter(|p| !p.is_empty() && p != "change-me")
    .context("set a password with DANTE_CARD_PASSWORD (the web app controls the Dante network)")?;

  let hostname = gethostname::gethostname().to_string_lossy().to_string();
  let ips: Vec<IpAddr> = if_addrs::get_if_addrs()
    .map(|l| l.into_iter().map(|i| i.ip()).filter(|ip| ip.is_ipv4()).collect())
    .unwrap_or_default();

  let hub = hub::Hub::new(args.data_dir.clone());
  let devices = args
    .devices
    .iter()
    .filter(|d| !d.trim().is_empty())
    .map(|d| parse_device_addr(d))
    .collect::<Result<Vec<_>>>()?;
  hub.start(devices);

  if !args.osc.eq_ignore_ascii_case("off") {
    let listen: SocketAddr = args.osc.parse().with_context(|| format!("bad OSC address {}", args.osc))?;
    let allow = args
      .osc_allow
      .iter()
      .filter(|a| !a.trim().is_empty())
      .map(|a| a.trim().parse::<IpAddr>().with_context(|| format!("bad OSC allow address {a}")))
      .collect::<Result<Vec<_>>>()?;
    osc::Osc::start(listen, hub.clone(), allow)?;
  }

  start_midi_presets(hub.clone());

  let ctx = Arc::new(web::Context {
    auth: auth::Auth::new(password, &args.data_dir),
    hub,
    http_port: args.http.port(),
    hostname,
    ips,
    allowed_hosts: args.allow_hosts,
  });
  let listener = std::net::TcpListener::bind(args.http).with_context(|| format!("HTTP on {}", args.http))?;
  no_delay(&listener);
  let server = tiny_http::Server::from_listener(listener, None).map_err(|e| anyhow::anyhow!("HTTP on {}: {e}", args.http))?;
  log::info!("web app on http://{}/", args.http);
  web::serve(server, ctx);
  Ok(())
}
