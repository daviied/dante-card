//! Bluetooth audio for `dante-card devices`: pairing, the list of paired devices and their
//! connections, through BlueZ over D-Bus. Each paired phone (source) becomes a Dante device
//! that transmits what it plays; each paired speaker (destination) one that plays what Dante
//! sends it. The audio goes through bluez-alsa's ALSA PCMs, which [`crate::devices`] opens like
//! any sound card.
//!
//! Pairing is only accepted while the pairing window (started from the web UI) is open. Known
//! devices are trusted, so they reconnect at any time; speakers are called every
//! [`RECONNECT_EVERY`] while they are away.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use bluer::agent::{Agent, ReqError};
use bluer::{Adapter, Address, Session, Uuid};
use futures::StreamExt;
use log::{info, warn};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use dc_core::inferno::{BT_SLOTS, PID_BT_FIRST};
use dc_proto::agent::Request;
use dc_proto::config::{valid_device_name, Config};

use crate::devices::{relaxed_dante_config, Endpoint, Spec};

/// Names, levels and Dante slots of the paired devices.
pub const REGISTRY_PATH: &str = "/etc/dante-card/bluetooth.json";
const MAX_PAIRING: Duration = Duration::from_secs(600);
const MAX_DEVICES: u16 = BT_SLOTS;
const RECONNECT_EVERY: Duration = Duration::from_secs(20);
const A2DP_SOURCE: Uuid = Uuid::from_u128(0x0000110a_0000_1000_8000_00805f9b34fb);
const A2DP_SINK: Uuid = Uuid::from_u128(0x0000110b_0000_1000_8000_00805f9b34fb);

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    /// Plays into the Pi: Dante transmit channels.
    Phone,
    /// The Pi plays into it: Dante receive channels.
    Speaker,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Entry {
    /// Its name in Dante Controller.
    pub name: String,
    /// Its own Bluetooth name.
    pub label: String,
    pub kind: Kind,
    pub level_db: f64,
    /// Fixes its Dante process ID and ports.
    pub slot: u16,
    /// For tests: an ALSA PCM used in place of the Bluetooth stream. Such an entry needs no
    /// Bluetooth device and is never removed by itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pcm: Option<String>,
}

type Registry = BTreeMap<String, Entry>;

#[derive(Serialize, Deserialize, Default)]
struct RegistryFile {
    devices: Registry,
}

fn load_registry() -> Result<Registry> {
    match std::fs::read_to_string(REGISTRY_PATH) {
        Ok(text) => Ok(serde_json::from_str::<RegistryFile>(&text).with_context(|| format!("{REGISTRY_PATH} is not valid"))?.devices),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Registry::new()),
        Err(e) => Err(e).with_context(|| format!("cannot read {REGISTRY_PATH}")),
    }
}

fn save_registry(r: &Registry) -> Result<()> {
    let tmp = format!("{REGISTRY_PATH}.tmp");
    let mut text = serde_json::to_string_pretty(&json!({ "devices": r }))?;
    text.push('\n');
    std::fs::write(&tmp, text).with_context(|| format!("cannot write {tmp}"))?;
    std::fs::rename(&tmp, REGISTRY_PATH).with_context(|| format!("cannot replace {REGISTRY_PATH}"))?;
    Ok(())
}

/// What a device is from the audio roles it offers, or else its class of device.
fn kind_of(uuids: &HashSet<Uuid>, class: Option<u32>) -> Option<Kind> {
    let major = class.map(|c| (c >> 8) & 0x1f);
    match (uuids.contains(&A2DP_SOURCE), uuids.contains(&A2DP_SINK)) {
        (true, false) => Some(Kind::Phone),
        (false, true) => Some(Kind::Speaker),
        // Computers and phones offer both; audio gear that does is mostly a speaker.
        (true, true) => Some(if matches!(major, Some(1 | 2)) { Kind::Phone } else { Kind::Speaker }),
        (false, false) => match major {
            Some(2) => Some(Kind::Phone),
            Some(4) => Some(Kind::Speaker),
            _ => None,
        },
    }
}

/// "David's iPhone" -> "BT-Davids-iPhone".
fn dante_name_of(label: &str) -> String {
    let mut part = String::new();
    for c in label.chars() {
        if c.is_ascii_alphanumeric() {
            part.push(c);
        } else if (c.is_whitespace() || "-_.:/".contains(c)) && !part.is_empty() && !part.ends_with('-') {
            part.push('-');
        }
    }
    let n: String = format!("BT-{}", part.trim_end_matches('-')).chars().take(28).collect();
    match n.trim_end_matches('-') {
        "BT" => "BT-Audio".into(),
        t => t.into(),
    }
}

/// `base`, or `base-2`, `base-3`… if a device here already has that name.
fn unique_name(base: &str, reserved: &[String], registry: &Registry) -> String {
    let taken = |n: &str| reserved.iter().chain(registry.values().map(|e| &e.name)).any(|t| t.eq_ignore_ascii_case(n));
    if !taken(base) {
        return base.to_owned();
    }
    (2..).map(|k| format!("{base}-{k}")).find(|n| !taken(n)).unwrap()
}

fn free_slot(registry: &Registry) -> Option<u16> {
    (0..MAX_DEVICES).find(|s| !registry.values().any(|e| e.slot == *s))
}

#[derive(Default)]
struct Inner {
    enabled: bool,
    alias: String,
    /// Names of the other Dante devices here.
    reserved: Vec<String>,
    registry: Registry,
    /// Per device: connected. Shared with its audio thread.
    gates: HashMap<String, Arc<AtomicBool>>,
    connected: HashSet<String>,
    adapter: Option<Adapter>,
    error: Option<String>,
    powered: bool,
    address: String,
    pairing_until: Option<Instant>,
    nearby: Vec<Value>,
    /// Devices with a pairing or connection under way.
    busy: HashSet<String>,
    /// Outcome of the last request, for the web UI.
    message: Option<String>,
}

pub struct Bluetooth {
    inner: Mutex<Inner>,
    running: Arc<AtomicBool>,
    /// The Bluetooth thread's runtime, for requests that arrive from other threads.
    handle: Mutex<Option<tokio::runtime::Handle>>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Job {
    Pair,
    Connect,
    Disconnect,
    Remove,
}

struct Seen {
    addr: Address,
    paired: bool,
    trusted: bool,
    connected: bool,
    label: String,
    kind: Option<Kind>,
    rssi: Option<i16>,
}

impl Bluetooth {
    /// Starts talking to BlueZ on a thread of its own (retrying while it is not there) and
    /// serves the web UI's requests.
    pub fn start(running: Arc<AtomicBool>) -> Arc<Self> {
        let registry = load_registry().unwrap_or_else(|e| {
            warn!("{e:#}; starting with no Bluetooth devices");
            Registry::new()
        });
        let bt = Arc::new(Self { inner: Mutex::new(Inner { registry, ..Default::default() }), running, handle: Mutex::new(None) });
        let b = bt.clone();
        let spawned = std::thread::Builder::new().name("bluetooth".into()).spawn(move || {
            match tokio::runtime::Builder::new_current_thread().enable_all().build() {
                Ok(rt) => {
                    *b.handle.lock().unwrap() = Some(rt.handle().clone());
                    rt.block_on(b.main())
                }
                Err(e) => warn!("Bluetooth: {e}"),
            }
        });
        if let Err(e) = spawned {
            warn!("Bluetooth: {e}");
        }
        bt
    }

    /// Takes the settings: whether Bluetooth is on, its name, and the names already in use.
    pub fn configure(&self, cfg: &Config) {
        let mut i = self.inner.lock().unwrap();
        i.enabled = cfg.bluetooth.enabled;
        i.alias.clone_from(&cfg.bluetooth.alias);
        i.reserved = vec![cfg.bridge.name.clone(), cfg.usb_audio.name.clone(), cfg.spotify.name.clone(), cfg.mixer.name.clone()];
    }

    /// One Dante device per paired device, connected or not.
    pub fn specs(&self, cfg: &Config) -> Vec<Spec> {
        let mut i = self.inner.lock().unwrap();
        let entries: Vec<(String, Entry)> = i.registry.iter().map(|(a, e)| (a.clone(), e.clone())).collect();
        entries
            .into_iter()
            .map(|(addr, e)| {
                let phone = e.kind == Kind::Phone;
                let gate = if e.pcm.is_some() { None } else { Some(i.gates.entry(addr.clone()).or_default().clone()) };
                let endpoint = Endpoint {
                    pcm: e.pcm.clone().unwrap_or_else(|| format!("bluealsa:DEV={addr},PROFILE=a2dp")),
                    usb_card: false,
                    bursty: true,
                    gate,
                    // A speaker takes audio in bursts: ~85 ms of buffer keeps it from running dry
                    // (a Bluetooth speaker adds 100 ms and more of its own anyway).
                    period: if phone { 256 } else { 1024 },
                    periods: 4,
                    // A phone sends in packets up to ~35 ms apart, and late ones come in a bunch;
                    // writing this far ahead rides them out.
                    lead_ms: if phone { 80.0 } else { 0.0 },
                };
                let (rx, tx) = if phone { (0, 2) } else { (2, 0) };
                Spec {
                    key: format!("bt:{addr}"),
                    label: e.label.clone(),
                    kind: if phone { "bt_source" } else { "bt_destination" },
                    dante: relaxed_dante_config(cfg, &e.name, "Bluetooth audio", PID_BT_FIRST + e.slot, rx, tx),
                    output: (!phone).then(|| endpoint.clone()),
                    input: phone.then_some(endpoint),
                    mixer: false,
                    level_db: e.level_db,
                }
            })
            .collect()
    }

    fn pairing(&self) -> bool {
        self.inner.lock().unwrap().pairing_until.is_some_and(|t| Instant::now() < t)
    }

    fn known(&self, a: Address) -> bool {
        self.inner.lock().unwrap().registry.contains_key(&a.to_string())
    }

    /// Accepts pairing only while the window is open, and connections from known devices.
    fn agent(self: &Arc<Self>) -> Agent {
        let (b1, b2, b3) = (self.clone(), self.clone(), self.clone());
        let answer = |ok: bool| -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), ReqError>> + Send>> {
            Box::pin(async move {
                if ok {
                    Ok(())
                } else {
                    Err(ReqError::Rejected)
                }
            })
        };
        Agent {
            request_default: true,
            request_confirmation: Some(Box::new(move |r| {
                let ok = b1.pairing();
                info!("Bluetooth: {} asks to pair (code {:06}): {}", r.device, r.passkey, if ok { "accepted" } else { "refused, pairing is closed" });
                answer(ok)
            })),
            request_authorization: Some(Box::new(move |r| {
                let ok = b2.pairing();
                info!("Bluetooth: {} asks to pair: {}", r.device, if ok { "accepted" } else { "refused, pairing is closed" });
                answer(ok)
            })),
            authorize_service: Some(Box::new(move |r| {
                let ok = b3.pairing() || b3.known(r.device);
                if !ok {
                    info!("Bluetooth: {} refused (not paired here)", r.device);
                }
                answer(ok)
            })),
            ..Default::default()
        }
    }

    async fn main(self: Arc<Self>) {
        let mut last_error = String::new();
        while self.running.load(Ordering::Relaxed) {
            if let Err(e) = self.clone().session().await {
                let text = format!("{e:#}");
                if text != last_error {
                    warn!("Bluetooth: {text}");
                    last_error = text.clone();
                }
                let mut i = self.inner.lock().unwrap();
                i.error = Some(text);
                i.adapter = None;
                i.powered = false;
                i.connected.clear();
                for g in i.gates.values() {
                    g.store(false, Ordering::Relaxed);
                }
            }
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
    }

    async fn session(self: Arc<Self>) -> Result<()> {
        let session = Session::new().await.context("cannot reach BlueZ (is bluetooth.service running?)")?;
        let adapter = session.default_adapter().await.context("no Bluetooth adapter")?;
        let _agent = session.register_agent(self.agent()).await.context("cannot register the pairing agent")?;
        let address = adapter.address().await?.to_string();
        info!("Bluetooth adapter {} ({address})", adapter.name());
        {
            let mut i = self.inner.lock().unwrap();
            i.adapter = Some(adapter.clone());
            i.error = None;
            i.address = address;
        }
        // Not visible to new devices until the pairing window opens.
        let _ = adapter.set_discoverable(false).await;
        let _ = adapter.set_pairable(false).await;

        let mut discovery: Option<tokio::task::JoinHandle<()>> = None;
        let mut next_reconnect = Instant::now() + Duration::from_secs(5);
        while self.running.load(Ordering::Relaxed) {
            let (enabled, alias, until) = {
                let i = self.inner.lock().unwrap();
                (i.enabled, i.alias.clone(), i.pairing_until)
            };
            let powered = adapter.is_powered().await?;
            if powered != enabled {
                adapter.set_powered(enabled).await.with_context(|| format!("cannot switch the adapter {}", if enabled { "on" } else { "off" }))?;
                info!("Bluetooth {}", if enabled { "on" } else { "off" });
            }
            self.inner.lock().unwrap().powered = enabled;
            if enabled && adapter.alias().await? != alias {
                adapter.set_alias(alias).await.context("cannot set the Bluetooth name")?;
            }

            let open = enabled && until.is_some_and(|t| Instant::now() < t);
            if open && discovery.is_none() {
                adapter.set_pairable(true).await?;
                adapter.set_discoverable_timeout(0).await?;
                adapter.set_discoverable(true).await?;
                let a = adapter.clone();
                discovery = Some(tokio::spawn(async move {
                    // Searching lasts as long as this stream.
                    match a.discover_devices().await {
                        Ok(s) => {
                            let mut s = Box::pin(s);
                            while s.next().await.is_some() {}
                        }
                        Err(e) => info!("Bluetooth: cannot search for speakers: {e}"),
                    }
                }));
                info!("Bluetooth pairing open");
            } else if !open && discovery.is_some() {
                if let Some(d) = discovery.take() {
                    d.abort();
                }
                let _ = adapter.set_discoverable(false).await;
                let _ = adapter.set_pairable(false).await;
                let mut i = self.inner.lock().unwrap();
                i.pairing_until = None;
                i.nearby.clear();
                info!("Bluetooth pairing closed");
            }

            if enabled {
                self.sync(&adapter, open).await?;
                if Instant::now() >= next_reconnect {
                    next_reconnect = Instant::now() + RECONNECT_EVERY;
                    self.reconnect_speakers(&adapter);
                }
            } else {
                let mut i = self.inner.lock().unwrap();
                i.connected.clear();
                for g in i.gates.values() {
                    g.store(false, Ordering::Relaxed);
                }
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        if let Some(d) = discovery {
            d.abort();
        }
        Ok(())
    }

    /// Brings the device list in line with BlueZ: new paired audio devices get a Dante device,
    /// forgotten ones lose theirs.
    async fn sync(&self, adapter: &Adapter, open: bool) -> Result<()> {
        let mut seen = Vec::new();
        for addr in adapter.device_addresses().await? {
            let d = adapter.device(addr)?;
            let uuids = d.uuids().await.ok().flatten().unwrap_or_default();
            let class = d.class().await.ok().flatten();
            seen.push(Seen {
                addr,
                paired: d.is_paired().await.unwrap_or(false),
                trusted: d.is_trusted().await.unwrap_or(false),
                connected: d.is_connected().await.unwrap_or(false),
                label: d.alias().await.unwrap_or_else(|_| addr.to_string()),
                kind: kind_of(&uuids, class),
                rssi: d.rssi().await.ok().flatten(),
            });
        }
        // Trusted devices reconnect without asking.
        for s in seen.iter().filter(|s| s.paired && !s.trusted && s.kind.is_some()) {
            let _ = adapter.device(s.addr)?.set_trusted(true).await;
        }

        let mut i = self.inner.lock().unwrap();
        let i = &mut *i;
        let paired: HashSet<String> = seen.iter().filter(|s| s.paired && s.kind.is_some()).map(|s| s.addr.to_string()).collect();
        let before = i.registry.clone();
        i.registry.retain(|a, e| e.pcm.is_some() || paired.contains(a));
        for s in seen.iter().filter(|s| s.paired) {
            let (Some(kind), key) = (s.kind, s.addr.to_string()) else { continue };
            if let Some(e) = i.registry.get_mut(&key) {
                e.label.clone_from(&s.label);
                continue;
            }
            let Some(slot) = free_slot(&i.registry) else {
                warn!("Bluetooth: \"{}\" is paired, but {MAX_DEVICES} devices already have a Dante device", s.label);
                continue;
            };
            let name = unique_name(&dante_name_of(&s.label), &i.reserved, &i.registry);
            info!("Bluetooth {} \"{}\" paired: Dante device \"{name}\"", if kind == Kind::Phone { "phone" } else { "speaker" }, s.label);
            i.registry.insert(key, Entry { name, label: s.label.clone(), kind, level_db: 0.0, slot, pcm: None });
        }
        if i.registry != before {
            if let Err(e) = save_registry(&i.registry) {
                warn!("{e:#}");
            }
        }

        i.connected = seen.iter().filter(|s| s.paired && s.connected).map(|s| s.addr.to_string()).collect();
        for (a, g) in &i.gates {
            g.store(i.connected.contains(a), Ordering::Relaxed);
        }
        i.nearby = if open {
            let mut v: Vec<&Seen> = seen.iter().filter(|s| !s.paired && s.rssi.is_some() && s.kind == Some(Kind::Speaker)).collect();
            v.sort_by_key(|s| -s.rssi.unwrap_or(-127));
            v.iter().map(|s| json!({ "address": s.addr.to_string(), "label": s.label, "rssi": s.rssi })).collect()
        } else {
            Vec::new()
        };
        Ok(())
    }

    fn reconnect_speakers(self: &Arc<Self>, adapter: &Adapter) {
        let todo: Vec<String> = {
            let i = self.inner.lock().unwrap();
            i.registry
                .iter()
                .filter(|(a, e)| e.kind == Kind::Speaker && e.pcm.is_none() && !i.connected.contains(*a) && !i.busy.contains(*a))
                .map(|(a, _)| a.clone())
                .collect()
        };
        for a in todo {
            let _ = self.spawn_job(adapter, a, Job::Connect, true);
        }
    }

    /// Runs a slow BlueZ request in the background; the web UI sees the outcome in `message`.
    fn spawn_job(self: &Arc<Self>, adapter: &Adapter, addr: String, job: Job, quiet: bool) -> Result<()> {
        let address: Address = addr.parse().map_err(|_| anyhow!("{addr} is not a Bluetooth address"))?;
        let label = {
            let mut i = self.inner.lock().unwrap();
            if !i.busy.insert(addr.clone()) {
                bail!("{addr} is busy");
            }
            i.message = None;
            i.registry.get(&addr).map(|e| e.label.clone())
        };
        let (b, a) = (self.clone(), adapter.clone());
        let handle = self.handle.lock().unwrap().clone().ok_or_else(|| anyhow!("Bluetooth is not running"))?;
        handle.spawn(async move {
            let r = tokio::time::timeout(Duration::from_secs(40), run_job(&a, address, job)).await.unwrap_or_else(|_| Err(anyhow!("no answer")));
            let label = match label {
                Some(l) => l,
                None => match a.device(address) {
                    Ok(d) => d.alias().await.unwrap_or_else(|_| addr.clone()),
                    Err(_) => addr.clone(),
                },
            };
            let mut i = b.inner.lock().unwrap();
            i.busy.remove(&addr);
            if quiet {
                return;
            }
            i.message = Some(match r {
                Ok(()) => format!(
                    "{label}: {}",
                    match job {
                        Job::Pair => "paired",
                        Job::Connect => "connected",
                        Job::Disconnect => "disconnected",
                        Job::Remove => "removed",
                    }
                ),
                Err(e) => {
                    info!("Bluetooth {label}: {e:#}");
                    format!("{label}: {e:#}")
                }
            });
        });
        Ok(())
    }

    /// A request from the agent; every answer is the current state.
    pub fn command(self: &Arc<Self>, req: &Request) -> Result<Value> {
        let norm = |a: &str| a.to_ascii_uppercase();
        let adapter = || self.inner.lock().unwrap().adapter.clone().ok_or_else(|| anyhow!("Bluetooth is not available"));
        match req {
            Request::BtList => {}
            Request::BtPairable { seconds } => {
                let mut i = self.inner.lock().unwrap();
                if *seconds > 0 && !i.enabled {
                    bail!("turn Bluetooth on first");
                }
                let window = Duration::from_secs(*seconds as u64).min(MAX_PAIRING);
                i.pairing_until = (*seconds > 0).then(|| Instant::now() + window);
                i.message = None;
            }
            Request::BtPair { address } => self.spawn_job(&adapter()?, norm(address), Job::Pair, false)?,
            Request::BtConnect { address } => self.spawn_job(&adapter()?, norm(address), Job::Connect, false)?,
            Request::BtDisconnect { address } => self.spawn_job(&adapter()?, norm(address), Job::Disconnect, false)?,
            Request::BtForget { address } => {
                let a = norm(address);
                let test = {
                    let mut i = self.inner.lock().unwrap();
                    let e = i.registry.remove(&a);
                    save_registry(&i.registry)?;
                    e.is_some_and(|e| e.pcm.is_some())
                };
                if !test {
                    self.spawn_job(&adapter()?, a, Job::Remove, false)?;
                }
            }
            Request::BtUpdate { address, name, level_db } => {
                let a = norm(address);
                let mut i = self.inner.lock().unwrap();
                let mut e = i.registry.get(&a).cloned().ok_or_else(|| anyhow!("{a} is not paired here"))?;
                if let Some(n) = name {
                    if !valid_device_name(n) {
                        bail!("Dante name must be 1-31 characters: letters, digits and '-'");
                    }
                    let clash = i.reserved.iter().any(|r| r.eq_ignore_ascii_case(n))
                        || i.registry.iter().any(|(k, o)| k != &a && o.name.eq_ignore_ascii_case(n));
                    if clash {
                        bail!("another Dante device here is already called {n}");
                    }
                    e.name.clone_from(n);
                }
                if let Some(l) = level_db {
                    if !(-60.0..=12.0).contains(l) {
                        bail!("level must be between -60 and +12 dB");
                    }
                    e.level_db = *l;
                }
                i.registry.insert(a, e);
                save_registry(&i.registry)?;
            }
            _ => bail!("not a Bluetooth request"),
        }
        Ok(self.state())
    }

    fn state(&self) -> Value {
        let i = self.inner.lock().unwrap();
        let left = i.pairing_until.map_or(0, |t| t.saturating_duration_since(Instant::now()).as_secs());
        json!({
            "enabled": i.enabled,
            "available": i.adapter.is_some(),
            "error": i.error,
            "powered": i.powered,
            "address": i.address,
            "alias": i.alias,
            "pairing_s": left,
            "message": i.message,
            "devices": i.registry.iter().map(|(a, e)| json!({
                "address": a,
                "name": e.name,
                "label": e.label,
                "kind": e.kind,
                "level_db": e.level_db,
                "connected": e.pcm.is_some() || i.connected.contains(a),
                "busy": i.busy.contains(a),
                "test": e.pcm.is_some(),
            })).collect::<Vec<_>>(),
            "nearby": i.nearby,
        })
    }
}

async fn run_job(a: &Adapter, addr: Address, job: Job) -> Result<()> {
    let d = a.device(addr)?;
    match job {
        Job::Pair => {
            if !d.is_paired().await? {
                d.pair().await.context("cannot pair (is it in pairing mode?)")?;
            }
            d.set_trusted(true).await?;
            d.connect().await.context("paired, but cannot connect")?;
        }
        Job::Connect => d.connect().await.context("cannot connect (is it on and in range?)")?,
        Job::Disconnect => d.disconnect().await?,
        Job::Remove => a.remove_device(addr).await?,
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kinds() {
        let set = |u: &[Uuid]| u.iter().copied().collect::<HashSet<_>>();
        assert_eq!(kind_of(&set(&[A2DP_SOURCE]), None), Some(Kind::Phone));
        assert_eq!(kind_of(&set(&[A2DP_SINK]), None), Some(Kind::Speaker));
        assert_eq!(kind_of(&set(&[A2DP_SOURCE, A2DP_SINK]), Some(0x5a020c)), Some(Kind::Phone));
        assert_eq!(kind_of(&set(&[A2DP_SOURCE, A2DP_SINK]), Some(0x240414)), Some(Kind::Speaker));
        assert_eq!(kind_of(&set(&[]), Some(0x240418)), Some(Kind::Speaker));
        assert_eq!(kind_of(&set(&[]), Some(0x000540)), None);
    }

    #[test]
    fn names() {
        assert_eq!(dante_name_of("David's iPhone"), "BT-Davids-iPhone");
        assert_eq!(dante_name_of("JBL Flip 5"), "BT-JBL-Flip-5");
        assert_eq!(dante_name_of("  ~~ "), "BT-Audio");
        assert!(dante_name_of("A very long speaker name that goes on and on").len() <= 28);
        assert!(valid_device_name(&dante_name_of("Ünïcode Spëaker!")));
        let mut r = Registry::new();
        let e = |name: &str, slot| Entry { name: name.into(), label: String::new(), kind: Kind::Speaker, level_db: 0.0, slot, pcm: None };
        r.insert("A".into(), e("BT-JBL", 0));
        assert_eq!(unique_name("BT-JBL", &[], &r), "BT-JBL-2");
        assert_eq!(unique_name("x32-usb", &["X32-USB".into()], &r), "x32-usb-2");
        assert_eq!(free_slot(&r), Some(1));
        r.insert("B".into(), e("BT-JBL-2", 2));
        assert_eq!(free_slot(&r), Some(1));
    }
}
