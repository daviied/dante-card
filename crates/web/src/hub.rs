//! Device registry: mDNS discovery, background polling, routing and presets.

use crate::arc;
use anyhow::{anyhow, bail, Context, Result};
use log::{info, warn};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const ARC_SERVICE: &str = "_netaudio-arc._udp.local.";
const POLL_INTERVAL: Duration = Duration::from_secs(2);
/// Channel names change rarely (renames from Dante Controller); re-read them this often.
const NAMES_INTERVAL: Duration = Duration::from_secs(20);
const FAILURES_UNTIL_OFFLINE: u32 = 2;

#[derive(Serialize, Clone, PartialEq)]
pub struct TxChannel {
  pub id: u16,
  pub name: String,
  pub factory_name: String,
}

#[derive(Serialize, Clone, PartialEq)]
pub struct RxChannel {
  pub id: u16,
  pub name: String,
  pub tx_channel: Option<String>,
  pub tx_device: Option<String>,
  pub status: u32,
  pub state: &'static str,
}

#[derive(Serialize, Clone, PartialEq)]
pub struct Device {
  pub name: String,
  pub ip: IpAddr,
  pub port: u16,
  pub manufacturer: String,
  pub model: String,
  pub manual: bool,
  pub online: bool,
  pub error: Option<String>,
  pub sample_rate: Option<u32>,
  pub tx: Vec<TxChannel>,
  pub rx: Vec<RxChannel>,
  #[serde(skip)]
  names_read: Option<Instant>,
  #[serde(skip)]
  failures: u32,
}

impl Device {
  fn new(name: String, addr: SocketAddr, manual: bool) -> Self {
    Self {
      name,
      ip: addr.ip(),
      port: addr.port(),
      manufacturer: String::new(),
      model: String::new(),
      manual,
      online: true,
      error: None,
      sample_rate: None,
      tx: vec![],
      rx: vec![],
      names_read: None,
      failures: 0,
    }
  }
  fn addr(&self) -> SocketAddr {
    SocketAddr::new(self.ip, self.port)
  }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Route {
  pub rx_device: String,
  pub rx_channel: u16,
  pub tx_device: String,
  pub tx_channel: String,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct RxRef {
  pub rx_device: String,
  pub rx_channel: u16,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct Preset {
  pub name: String,
  pub saved_at: u64,
  pub devices: Vec<String>,
  pub routes: Vec<Route>,
}

#[derive(Serialize, Deserialize, Default)]
struct Saved {
  #[serde(default)]
  manual_devices: Vec<SocketAddr>,
  #[serde(default)]
  presets: Vec<Preset>,
}

struct Inner {
  devices: BTreeMap<String, Device>,
  version: u64,
  saved: Saved,
  wake: bool,
  /// The preset recalled last (for OSC feedback).
  current_preset: Option<String>,
}

pub struct Hub {
  inner: Mutex<Inner>,
  wake: Condvar,
  data_file: PathBuf,
}

#[derive(Serialize)]
pub struct Snapshot {
  pub version: u64,
  pub devices: Vec<Device>,
}

impl Hub {
  pub fn new(data_dir: PathBuf) -> Arc<Self> {
    let data_file = data_dir.join("router.json");
    let saved: Saved = std::fs::read(&data_file)
      .ok()
      .and_then(|b| serde_json::from_slice(&b).map_err(|e| warn!("ignoring {}: {e}", data_file.display())).ok())
      .unwrap_or_default();
    Arc::new(Self {
      inner: Mutex::new(Inner { devices: BTreeMap::new(), version: 1, saved, wake: false, current_preset: None }),
      wake: Condvar::new(),
      data_file,
    })
  }

  fn save(&self, inner: &Inner) {
    let json = serde_json::to_vec_pretty(&inner.saved).expect("serializable");
    let tmp = self.data_file.with_extension("json.tmp");
    if let Err(e) = std::fs::write(&tmp, json).and_then(|_| std::fs::rename(&tmp, &self.data_file)) {
      warn!("could not save {}: {e}", self.data_file.display());
    }
  }

  pub fn snapshot(&self) -> Snapshot {
    let inner = self.inner.lock().unwrap();
    Snapshot { version: inner.version, devices: inner.devices.values().cloned().collect() }
  }

  pub fn version(&self) -> u64 {
    self.inner.lock().unwrap().version
  }

  /// Polls again now instead of at the next interval.
  pub fn kick(&self) {
    self.inner.lock().unwrap().wake = true;
    self.wake.notify_all();
  }

  fn addr_of(&self, device: &str) -> Result<SocketAddr> {
    let inner = self.inner.lock().unwrap();
    inner.devices.get(device).map(Device::addr).ok_or_else(|| anyhow!("unknown device {device}"))
  }

  pub fn start(self: &Arc<Self>, extra_devices: Vec<SocketAddr>) {
    let manual = {
      let mut inner = self.inner.lock().unwrap();
      for a in extra_devices {
        if !inner.saved.manual_devices.contains(&a) {
          inner.saved.manual_devices.push(a);
        }
      }
      inner.saved.manual_devices.clone()
    };
    for addr in manual {
      let hub = self.clone();
      std::thread::spawn(move || {
        if let Err(e) = hub.add_manual(addr, false) {
          warn!("manual device {addr}: {e:#}");
        }
      });
    }
    let hub = self.clone();
    std::thread::Builder::new().name("mdns".into()).spawn(move || hub.browse()).unwrap();
    let hub = self.clone();
    std::thread::Builder::new().name("poll".into()).spawn(move || hub.poll_loop()).unwrap();
  }

  fn browse(self: Arc<Self>) {
    use mdns_sd::{ServiceDaemon, ServiceEvent};
    let daemon = match ServiceDaemon::new() {
      Ok(d) => d,
      Err(e) => return warn!("mDNS unavailable, only manually added devices will show: {e}"),
    };
    let events = match daemon.browse(ARC_SERVICE) {
      Ok(r) => r,
      Err(e) => return warn!("mDNS browse failed: {e}"),
    };
    while let Ok(event) = events.recv() {
      match event {
        ServiceEvent::ServiceResolved(info) => {
          let name = instance_name(info.get_fullname());
          let Some(ip) = info.get_addresses().iter().map(|a| a.to_ip_addr()).find(|a| a.is_ipv4()) else { continue };
          let addr = SocketAddr::new(ip, info.get_port());
          let mut inner = self.inner.lock().unwrap();
          let dev = inner.devices.entry(name.clone()).or_insert_with(|| {
            info!("found {name} at {addr}");
            Device::new(name.clone(), addr, false)
          });
          if dev.addr() != addr {
            info!("{name} moved to {addr}");
            dev.ip = addr.ip();
            dev.port = addr.port();
            dev.names_read = None;
          }
          dev.manufacturer = info.get_property_val_str("mf").unwrap_or_default().to_string();
          dev.model = info.get_property_val_str("model").unwrap_or_default().to_string();
          dev.failures = 0;
          inner.wake = true;
          drop(inner);
          self.wake.notify_all();
        }
        ServiceEvent::ServiceRemoved(_, fullname) => {
          let name = instance_name(&fullname);
          let mut inner = self.inner.lock().unwrap();
          if let Some(dev) = inner.devices.get_mut(&name) {
            if !dev.manual && dev.online {
              info!("{name} left the network");
              dev.online = false;
              inner.version += 1;
            }
          }
        }
        _ => {}
      }
    }
  }

  pub fn add_manual(&self, addr: SocketAddr, remember: bool) -> Result<String> {
    let name = arc::device_name(addr).with_context(|| format!("no Dante device answered at {addr}"))?;
    let mut inner = self.inner.lock().unwrap();
    let dev = inner.devices.entry(name.clone()).or_insert_with(|| Device::new(name.clone(), addr, true));
    dev.ip = addr.ip();
    dev.port = addr.port();
    dev.manual = true;
    dev.names_read = None;
    if remember && !inner.saved.manual_devices.contains(&addr) {
      inner.saved.manual_devices.push(addr);
      self.save(&inner);
    }
    inner.wake = true;
    inner.version += 1;
    drop(inner);
    self.wake.notify_all();
    Ok(name)
  }

  /// Drops a device from the list (and from the saved manual devices). mDNS brings it back if
  /// it is still announcing itself.
  pub fn forget(&self, device: &str) {
    let mut inner = self.inner.lock().unwrap();
    if let Some(dev) = inner.devices.remove(device) {
      let addr = dev.addr();
      inner.saved.manual_devices.retain(|a| *a != addr);
      self.save(&inner);
      inner.version += 1;
    }
  }

  fn poll_loop(self: Arc<Self>) {
    loop {
      let work: Vec<(String, SocketAddr, bool)> = {
        let inner = self.inner.lock().unwrap();
        inner
          .devices
          .values()
          .filter(|d| d.online || d.manual || d.failures < 10)
          .map(|d| (d.name.clone(), d.addr(), d.names_read.map_or(true, |t| t.elapsed() > NAMES_INTERVAL)))
          .collect()
      };
      let results: Vec<_> = std::thread::scope(|s| {
        let handles: Vec<_> = work
          .iter()
          .map(|(name, addr, names)| {
            let (addr, names) = (*addr, *names);
            (name, s.spawn(move || poll_device(addr, names)))
          })
          .collect();
        handles.into_iter().map(|(n, h)| (n.clone(), h.join().unwrap())).collect()
      });
      {
        let mut inner = self.inner.lock().unwrap();
        let mut changed = false;
        for (name, result) in results {
          let Some(dev) = inner.devices.get_mut(&name) else { continue };
          let before = dev.clone();
          match result {
            Ok(p) => {
              dev.failures = 0;
              dev.online = true;
              dev.error = None;
              if let Some((tx, rate)) = p.tx {
                dev.tx = tx;
                dev.sample_rate = rate.or(dev.sample_rate);
                dev.names_read = Some(Instant::now());
              }
              dev.rx = p.rx;
            }
            Err(e) => {
              dev.failures += 1;
              if dev.failures >= FAILURES_UNTIL_OFFLINE {
                dev.online = false;
                dev.error = Some(format!("{e:#}"));
                dev.names_read = None;
              }
            }
          }
          changed |= *dev != before;
        }
        if changed {
          inner.version += 1;
        }
      }
      let inner = self.inner.lock().unwrap();
      let (mut inner, _) = self.wake.wait_timeout_while(inner, POLL_INTERVAL, |i| !i.wake).unwrap();
      inner.wake = false;
    }
  }

  pub fn subscribe(&self, routes: &[Route]) -> Vec<String> {
    let mut errors = Vec::new();
    let mut by_device: BTreeMap<&str, Vec<&Route>> = BTreeMap::new();
    for r in routes {
      by_device.entry(r.rx_device.as_str()).or_default().push(r);
    }
    for (device, routes) in by_device {
      let addr = match self.addr_of(device) {
        Ok(a) => a,
        Err(e) => {
          errors.push(format!("{e:#}"));
          continue;
        }
      };
      for chunk in routes.chunks(arc::SUBSCRIBE_BATCH) {
        let subs: Vec<_> = chunk
          .iter()
          .map(|r| arc::Subscription { rx_channel: r.rx_channel, tx_channel: &r.tx_channel, tx_device: &r.tx_device })
          .collect();
        match arc::subscribe(addr, &subs) {
          Ok(()) => self.mark(device, chunk.iter().map(|r| (r.rx_channel, Some((&r.tx_device, &r.tx_channel))))),
          Err(e) => errors.push(format!("{device}: {e:#}")),
        }
      }
    }
    self.kick();
    errors
  }

  pub fn unsubscribe(&self, channels: &[RxRef]) -> Vec<String> {
    let mut errors = Vec::new();
    for c in channels {
      match self.addr_of(&c.rx_device).and_then(|addr| arc::unsubscribe(addr, c.rx_channel)) {
        Ok(()) => self.mark(&c.rx_device, [(c.rx_channel, None)]),
        Err(e) => errors.push(format!("{} {}: {e:#}", c.rx_device, c.rx_channel)),
      }
    }
    self.kick();
    errors
  }

  /// Shows a change right away; the next poll replaces it with what the device reports.
  fn mark<'a>(&self, device: &str, changes: impl IntoIterator<Item = (u16, Option<(&'a String, &'a String)>)>) {
    let mut inner = self.inner.lock().unwrap();
    let Some(dev) = inner.devices.get_mut(device) else { return };
    for (id, sub) in changes {
      if let Some(ch) = dev.rx.iter_mut().find(|c| c.id == id) {
        ch.tx_device = sub.map(|s| s.0.clone());
        ch.tx_channel = sub.map(|s| s.1.clone());
        ch.status = 0;
        ch.state = if sub.is_some() { "pending" } else { "none" };
      }
    }
    inner.version += 1;
  }

  pub fn rename(&self, device: &str, rx: bool, channel: u16, name: &str) -> Result<()> {
    if !arc::valid_name(name) {
      bail!("channel names are 1-31 characters without = . or @");
    }
    let addr = self.addr_of(device)?;
    if rx {
      arc::rename_rx(addr, channel, name)?;
    } else {
      arc::rename_tx(addr, channel, name)?;
    }
    if let Some(dev) = self.inner.lock().unwrap().devices.get_mut(device) {
      dev.names_read = None;
    }
    self.kick();
    Ok(())
  }

  pub fn presets(&self) -> Vec<Preset> {
    self.inner.lock().unwrap().saved.presets.clone()
  }

  /// Saves the current subscriptions of the given devices (all online devices if empty).
  pub fn save_preset(&self, name: &str, devices: &[String]) -> Result<Preset> {
    let name = name.trim();
    if name.is_empty() || name.len() > 64 {
      bail!("preset name must be 1-64 characters");
    }
    let mut inner = self.inner.lock().unwrap();
    let chosen: Vec<&Device> = inner
      .devices
      .values()
      .filter(|d| if devices.is_empty() { d.online } else { devices.contains(&d.name) })
      .collect();
    if chosen.is_empty() {
      bail!("no devices to save");
    }
    let preset = Preset {
      name: name.to_string(),
      saved_at: SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0),
      devices: chosen.iter().map(|d| d.name.clone()).collect(),
      routes: chosen
        .iter()
        .flat_map(|d| {
          d.rx.iter().filter_map(|c| {
            Some(Route {
              rx_device: d.name.clone(),
              rx_channel: c.id,
              tx_device: c.tx_device.clone()?,
              tx_channel: c.tx_channel.clone()?,
            })
          })
        })
        .collect(),
    };
    inner.saved.presets.retain(|p| p.name != preset.name);
    inner.saved.presets.push(preset.clone());
    inner.saved.presets.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
    self.save(&inner);
    Ok(preset)
  }

  /// Recalls a preset: makes its routes and clears the other channels of the devices it covers.
  pub fn apply_preset(&self, name: &str) -> Result<Vec<String>> {
    let (preset, clear) = {
      let inner = self.inner.lock().unwrap();
      let preset = inner.saved.presets.iter().find(|p| p.name == name).cloned().ok_or_else(|| anyhow!("no preset {name}"))?;
      let clear: Vec<RxRef> = inner
        .devices
        .values()
        .filter(|d| preset.devices.contains(&d.name))
        .flat_map(|d| {
          d.rx
            .iter()
            .filter(|c| c.tx_channel.is_some())
            .filter(|c| !preset.routes.iter().any(|r| r.rx_device == d.name && r.rx_channel == c.id))
            .map(|c| RxRef { rx_device: d.name.clone(), rx_channel: c.id })
        })
        .collect();
      (preset, clear)
    };
    let mut errors = self.unsubscribe(&clear);
    errors.extend(self.subscribe(&preset.routes));
    self.inner.lock().unwrap().current_preset = Some(preset.name.clone());
    Ok(errors)
  }

  pub fn current_preset(&self) -> Option<String> {
    self.inner.lock().unwrap().current_preset.clone()
  }

  /// A preset by name (any case) or 1-based number in the sorted list.
  pub fn preset_name(&self, key: &str) -> Result<String> {
    let inner = self.inner.lock().unwrap();
    let p = &inner.saved.presets;
    let found = match key.trim().parse::<usize>() {
      Ok(n) if n >= 1 && n <= p.len() && !p.iter().any(|x| x.name == key) => Some(&p[n - 1]),
      _ => p.iter().find(|x| x.name.eq_ignore_ascii_case(key.trim())),
    };
    found.map(|x| x.name.clone()).ok_or_else(|| anyhow!("no preset {key}"))
  }

  /// The device's exact name, matched without regard to case.
  fn device_name(&self, name: &str) -> Result<String> {
    let inner = self.inner.lock().unwrap();
    if inner.devices.contains_key(name) {
      return Ok(name.to_owned());
    }
    inner.devices.keys().find(|k| k.eq_ignore_ascii_case(name)).cloned().ok_or_else(|| anyhow!("unknown device {name}"))
  }

  /// An RX channel id from its name or 1-based number.
  fn rx_id(&self, device: &str, ch: &str) -> Result<u16> {
    let inner = self.inner.lock().unwrap();
    let dev = inner.devices.get(device).ok_or_else(|| anyhow!("unknown device {device}"))?;
    if let Some(c) = dev.rx.iter().find(|c| c.name.eq_ignore_ascii_case(ch)) {
      return Ok(c.id);
    }
    match ch.parse::<u16>() {
      Ok(n) if dev.rx.iter().any(|c| c.id == n) => Ok(n),
      _ => bail!("{device} has no receive channel {ch}"),
    }
  }

  /// A TX channel's name from its name or 1-based number.
  fn tx_channel_name(&self, device: &str, ch: &str) -> Result<String> {
    let inner = self.inner.lock().unwrap();
    let dev = inner.devices.get(device).ok_or_else(|| anyhow!("unknown device {device}"))?;
    if let Some(c) = dev.tx.iter().find(|c| c.name.eq_ignore_ascii_case(ch)) {
      return Ok(c.name.clone());
    }
    match ch.parse::<u16>() {
      Ok(n) => dev.tx.iter().find(|c| c.id == n).map(|c| c.name.clone()).ok_or_else(|| anyhow!("{device} has no transmit channel {ch}")),
      // A device that has not been read yet: trust the name.
      Err(_) if dev.tx.is_empty() => Ok(ch.to_owned()),
      Err(_) => bail!("{device} has no transmit channel {ch}"),
    }
  }

  /// One route by device and channel names (or 1-based channel numbers), as OSC gives them.
  pub fn route_named(&self, rx_device: &str, rx_ch: &str, tx_device: &str, tx_ch: &str) -> Result<Vec<String>> {
    let rx_device = self.device_name(rx_device)?;
    let rx_channel = self.rx_id(&rx_device, rx_ch)?;
    // The transmitter may be on another subnet and unknown here; then its name is used as given.
    let (tx_device, tx_channel) = match self.device_name(tx_device) {
      Ok(d) => {
        let c = self.tx_channel_name(&d, tx_ch)?;
        (d, c)
      }
      Err(_) => (tx_device.to_owned(), tx_ch.to_owned()),
    };
    Ok(self.subscribe(&[Route { rx_device, rx_channel, tx_device, tx_channel }]))
  }

  pub fn unroute_named(&self, rx_device: &str, rx_ch: &str) -> Result<Vec<String>> {
    let rx_device = self.device_name(rx_device)?;
    let rx_channel = self.rx_id(&rx_device, rx_ch)?;
    Ok(self.unsubscribe(&[RxRef { rx_device, rx_channel }]))
  }

  pub fn delete_preset(&self, name: &str) {
    let mut inner = self.inner.lock().unwrap();
    inner.saved.presets.retain(|p| p.name != name);
    self.save(&inner);
  }
}

struct Poll {
  tx: Option<(Vec<TxChannel>, Option<u32>)>,
  rx: Vec<RxChannel>,
}

fn poll_device(addr: SocketAddr, with_names: bool) -> Result<Poll> {
  let tx = if with_names {
    let counts = arc::channel_counts(addr)?;
    let (tx, rate) = arc::tx_channels(addr, counts.tx)?;
    Some((
      tx.into_iter().map(|c| TxChannel { id: c.id, name: c.name, factory_name: c.factory_name }).collect(),
      rate,
    ))
  } else {
    None
  };
  let rx = arc::rx_channels(addr)?
    .into_iter()
    .map(|c| RxChannel {
      state: arc::status_state(c.status, c.tx_channel.is_some()),
      id: c.id,
      name: c.name,
      tx_channel: c.tx_channel,
      tx_device: c.tx_device,
      status: c.status,
    })
    .collect();
  Ok(Poll { tx, rx })
}

fn instance_name(fullname: &str) -> String {
  let name = fullname.strip_suffix(ARC_SERVICE).unwrap_or(fullname);
  name.trim_end_matches('.').replace("\\032", " ").to_string()
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn instance_names() {
    assert_eq!(instance_name("X32-USB._netaudio-arc._udp.local."), "X32-USB");
  }
}
