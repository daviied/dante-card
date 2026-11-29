//! Network MIDI for the console: an RTP-MIDI session ([`crate::midi_net`]) bridged to the
//! console's USB MIDI port (ALSA rawmidi).
//!
//! * **Network -> console**: MIDI from every connected session is written to the console.
//! * **Console -> network**: whatever the console sends goes to every connected session.
//!
//! Dante carries no MIDI, so this runs beside it, as its own process (`dante-card midi`,
//! dante-card-midi.service): it keeps working while the audio service restarts or waits for a
//! console, and nothing in it can disturb audio. It re-reads the settings file every second
//! and restarts the session when the MIDI settings change. The session is advertised over
//! mDNS as `_apple-midi._udp`, which macOS, rtpMIDI and inferno-vsc list by themselves.

use std::collections::VecDeque;
use std::ffi::CStr;
use std::io::{ErrorKind, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use alsa::poll::{Descriptors, Flags};
use alsa::rawmidi::Rawmidi;
use alsa::Direction;
use anyhow::Result;
use log::{info, warn};
use searchfire::broadcast::{BroadcasterBuilder, BroadcasterHandle, ServiceBuilder};
use searchfire::dns::rr::Name;
use searchfire::net::{IpVersion, TargetInterface};
use serde::Serialize;

use dc_proto::config::{Config, CONFIG_PATH};

use crate::cards;
use crate::midi_net::{PeerRef, PeerStatus, Session, SessionConfig};
use crate::rtpmidi::{describe, message_len, MAX_SYSEX};
const REOPEN_EVERY: Duration = Duration::from_secs(2);
const ADVERTISE_EVERY: Duration = Duration::from_secs(10);
const RECENT: usize = 12;
/// Messages sent to the network in one packet when they queue up.
const BATCH: usize = 64;

/// The MIDI settings in effect.
#[derive(Clone, Debug, PartialEq)]
struct Settings {
    name: String,
    port: u16,
    connect: Vec<String>,
    /// `hw:<card>` or `port:<usb port>`.
    device: String,
    interface: Option<String>,
}

impl Settings {
    /// `None` while network MIDI is off.
    fn from(cfg: &Config) -> Option<Self> {
        let m = &cfg.midi;
        m.enabled.then(|| Self {
            name: if m.name.trim().is_empty() { cfg.bridge.name.clone() } else { m.name.clone() },
            port: m.port,
            connect: m.peers.clone(),
            device: if m.device.trim().is_empty() { cfg.bridge.device.clone() } else { m.device.clone() },
            interface: cfg.network.interface.clone(),
        })
    }
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct PortStatus {
    /// The ALSA rawmidi device in use.
    pub device: String,
    /// "open", or why it is not.
    pub state: String,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct MidiStatus {
    /// "off", "running" or an error message.
    pub state: String,
    pub name: String,
    pub port: u16,
    pub advertised: bool,
    /// The MIDI port setting in effect (`hw:` or `port:`).
    pub device: String,
    pub peers: Vec<PeerStatus>,
    pub to_console: PortStatus,
    pub from_console: PortStatus,
    /// MIDI messages sent to / received from the network.
    pub to_network: u64,
    pub from_network: u64,
    /// The last few messages (clock and active sensing left out), oldest first.
    pub recent: Vec<String>,
    pub updated_ms: u64,
}

/// Runs until `running` turns false, following the MIDI settings.
pub fn run(running: Arc<AtomicBool>) -> Result<()> {
    let mut current: Option<Settings> = None;
    let mut bridge: Option<Bridge> = None;
    let mut first = true;
    let mut last_err = String::new();
    while running.load(Ordering::Relaxed) {
        match Config::load(CONFIG_PATH) {
            Ok(cfg) => {
                last_err.clear();
                let want = Settings::from(&cfg);
                if first || want != current {
                    if let Some(b) = bridge.take() {
                        b.stop();
                    }
                    match &want {
                        Some(s) => bridge = Some(Bridge::start(s)),
                        None if !first => info!("network MIDI turned off"),
                        None => info!("network MIDI is off (midi.enabled)"),
                    }
                    current = want;
                    first = false;
                }
            }
            Err(e) => {
                if e != last_err {
                    warn!("{e}; keeping the MIDI settings in use");
                    last_err = e;
                }
            }
        }
        if let Some(b) = &mut bridge {
            b.retry_advertise();
        }
        let status = bridge.as_ref().map_or_else(|| MidiStatus { state: "off".into(), ..Default::default() }, Bridge::status);
        write_status(status);
        for _ in 0..10 {
            if !running.load(Ordering::Relaxed) {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    if let Some(b) = bridge.take() {
        b.stop();
    }
    let _ = std::fs::remove_file(dc_proto::agent::status_path("midi"));
    Ok(())
}

fn write_status(st: MidiStatus) {
    if let Ok(v) = serde_json::to_value(&st) {
        dc_core::status::write(&dc_proto::agent::status_path("midi"), v);
    }
}

struct Shared {
    status: Mutex<MidiStatus>,
    recent: Mutex<VecDeque<String>>,
    to_network: AtomicU64,
    from_network: AtomicU64,
    stop: AtomicBool,
}

impl Shared {
    fn note(&self, line: String) {
        let secs = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
        let mut r = self.recent.lock().unwrap();
        r.push_back(format!("{:02}:{:02}:{:02} {line}", secs / 3600 % 24, secs / 60 % 60, secs % 60));
        while r.len() > RECENT {
            r.pop_front();
        }
    }

    fn note_msg(&self, prefix: &str, m: &[u8]) {
        if !matches!(m.first(), Some(0xf8 | 0xfe)) {
            self.note(format!("{prefix} {}", describe(m)));
        }
    }

    fn set_port(&self, to_console: bool, device: &str, state: &str) {
        let mut st = self.status.lock().unwrap();
        let p = if to_console { &mut st.to_console } else { &mut st.from_console };
        *p = PortStatus { device: device.to_owned(), state: state.to_owned() };
    }
}

/// Resolves HOST:PORT entries to IPv4 addresses; returns the ones that failed.
fn resolve(list: &[String]) -> (Vec<SocketAddr>, Vec<String>) {
    let mut ok = vec![];
    let mut bad = vec![];
    for s in list {
        match s.to_socket_addrs().map(|mut a| a.find(SocketAddr::is_ipv4)) {
            Ok(Some(a)) => ok.push(a),
            _ => bad.push(s.clone()),
        }
    }
    (ok, bad)
}

/// IPv4 address of the Dante interface (`dante.interface`: a name or an address), or of the
/// interface with the default route.
fn interface_ip(spec: Option<&str>) -> Option<Ipv4Addr> {
    if let Some(ip) = spec.and_then(|s| s.parse().ok()) {
        return Some(ip);
    }
    let name = match spec {
        Some(s) => s.to_owned(),
        None => std::fs::read_to_string("/proc/net/route").ok()?.lines().skip(1).find_map(|l| {
            let mut f = l.split_whitespace();
            let iface = f.next()?;
            (f.next()? == "00000000").then(|| iface.to_owned())
        })?,
    };
    // SAFETY: the list from getifaddrs is only read before it is freed.
    unsafe {
        let mut list: *mut libc::ifaddrs = std::ptr::null_mut();
        if libc::getifaddrs(&mut list) != 0 {
            return None;
        }
        let mut found = None;
        let mut p = list;
        while !p.is_null() {
            let a = &*p;
            if !a.ifa_addr.is_null()
                && (*a.ifa_addr).sa_family as i32 == libc::AF_INET
                && CStr::from_ptr(a.ifa_name).to_str() == Ok(name.as_str())
            {
                let sin = &*(a.ifa_addr as *const libc::sockaddr_in);
                found = Some(Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr)));
                break;
            }
            p = a.ifa_next;
        }
        libc::freeifaddrs(list);
        found
    }
}

fn advertise(name: &str, ip: Ipv4Addr, port: u16) -> Option<BroadcasterHandle> {
    let ty = Name::from_labels(["_apple-midi", "_udp", "local"].iter().map(|s| s.as_bytes())).ok()?;
    let inst = Name::from_labels([name.as_bytes()]).ok()?;
    let service = ServiceBuilder::new(ty, inst, port).ok()?.add_ip_address(ip.into()).build().ok()?;
    let b = BroadcasterBuilder::new()
        .loopback()
        .interface_v4(TargetInterface::Specific(ip))
        .add_service(service)
        .build(IpVersion::V4)
        .map_err(|e| warn!("network MIDI: cannot advertise the session over mDNS: {e}"))
        .ok()?;
    info!("network MIDI: advertised over mDNS on {ip}");
    Some(b.run_in_background())
}

/// The ALSA rawmidi device of the card `spec` names, or why it cannot be used.
pub(crate) fn midi_device(spec: &str) -> Result<String, String> {
    match cards::find(spec) {
        None => Err(format!("{spec} is not connected")),
        Some(c) if !c.midi => Err(format!("{} (hw:{}) has no MIDI port", c.name, c.id)),
        Some(c) => Ok(format!("hw:{},0", c.index)),
    }
}

fn open_port(spec: &str, dir: Direction) -> Result<(Rawmidi, String), String> {
    let dev = midi_device(spec)?;
    // Input is read without blocking, so the thread can notice a stop or a settings change.
    let port = Rawmidi::new(&dev, dir, dir == Direction::Capture).map_err(|e| format!("cannot open {dev}: {e}"))?;
    Ok((port, dev))
}

struct Bridge {
    shared: Arc<Shared>,
    session: Option<Arc<Session>>,
    mdns: Option<BroadcasterHandle>,
    interface: Option<String>,
    next_advertise: Instant,
    threads: Vec<JoinHandle<()>>,
}

impl Bridge {
    /// Starts the session and the console's MIDI port. Problems end up in the status.
    fn start(s: &Settings) -> Self {
        let shared = Arc::new(Shared {
            status: Mutex::new(MidiStatus { state: "off".into(), device: s.device.clone(), ..Default::default() }),
            recent: Mutex::new(VecDeque::new()),
            to_network: AtomicU64::new(0),
            from_network: AtomicU64::new(0),
            stop: AtomicBool::new(false),
        });
        let mut me = Bridge {
            shared: shared.clone(),
            session: None,
            mdns: None,
            interface: s.interface.clone(),
            next_advertise: Instant::now(),
            threads: vec![],
        };
        // Everything bound for the console.
        let (out_tx, out_rx) = mpsc::channel::<Vec<u8>>();
        let (connect, bad) = resolve(&s.connect);
        for b in &bad {
            warn!("network MIDI: cannot resolve \"{b}\"; it is not invited");
        }

        let handler = {
            let (shared, out) = (shared.clone(), Mutex::new(out_tx));
            Box::new(move |peer: &PeerRef, m: &[u8]| {
                shared.from_network.fetch_add(1, Ordering::Relaxed);
                shared.note_msg(&format!("from {}:", peer.name), m);
                let _ = out.lock().unwrap().send(m.to_vec());
            })
        };
        let session = match Session::start(
            SessionConfig { name: s.name.clone(), bind: Ipv4Addr::UNSPECIFIED, port: s.port, connect },
            handler,
        ) {
            Ok(session) => session,
            Err(e) => {
                let msg = format!("cannot open UDP {}-{}: {e}", s.port, s.port + 1);
                warn!("network MIDI: {msg}");
                shared.status.lock().unwrap().state = msg;
                return me;
            }
        };
        {
            let mut st = shared.status.lock().unwrap();
            st.state = if bad.is_empty() { "running".into() } else { format!("running; cannot resolve {}", bad.join(", ")) };
            st.name = s.name.clone();
            st.port = session.port();
        }
        me.session = Some(session.clone());
        me.retry_advertise();

        let spec = s.device.clone();
        let sh = shared.clone();
        me.threads.push(
            std::thread::Builder::new()
                .name("midi-to-console".into())
                .spawn(move || to_console_thread(&sh, &spec, out_rx))
                .expect("thread"),
        );
        let spec = s.device.clone();
        me.threads.push(
            std::thread::Builder::new()
                .name("midi-from-console".into())
                .spawn(move || from_console_thread(&shared, &spec, Some(&*session)))
                .expect("thread"),
        );
        me
    }

    /// Advertises the session once the interface has an address (DHCP can be late at boot).
    fn retry_advertise(&mut self) {
        let Some(session) = &self.session else { return };
        if self.mdns.is_some() || Instant::now() < self.next_advertise {
            return;
        }
        self.next_advertise = Instant::now() + ADVERTISE_EVERY;
        if let Some(ip) = interface_ip(self.interface.as_deref()) {
            self.mdns = advertise(session.name(), ip, session.port());
        }
        self.shared.status.lock().unwrap().advertised = self.mdns.is_some();
    }

    fn status(&self) -> MidiStatus {
        let mut st = self.shared.status.lock().unwrap().clone();
        if let Some(s) = &self.session {
            st.peers = s.peers();
        }
        st.to_network = self.shared.to_network.load(Ordering::Relaxed);
        st.from_network = self.shared.from_network.load(Ordering::Relaxed);
        st.recent = self.shared.recent.lock().unwrap().iter().cloned().collect();
        st
    }

    fn stop(mut self) {
        self.shared.stop.store(true, Ordering::SeqCst);
        if let Some(s) = self.session.take() {
            s.stop();
            info!("network MIDI session stopped");
        }
        if let Some(m) = self.mdns.take() {
            let _ = m.shutdown();
        }
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}

fn to_console_thread(shared: &Shared, spec: &str, rx: mpsc::Receiver<Vec<u8>>) {
    let mut port: Option<Rawmidi> = None;
    let mut last_err = String::new();
    let mut retry_at = Instant::now();
    while !shared.stop.load(Ordering::Relaxed) {
        if port.is_none() && Instant::now() >= retry_at {
            match open_port(spec, Direction::Playback) {
                Ok((p, dev)) => {
                    info!("network MIDI: playing to the console's MIDI port {dev}");
                    shared.set_port(true, &dev, "open");
                    last_err.clear();
                    port = Some(p);
                }
                Err(e) => {
                    if e != last_err {
                        warn!("network MIDI: {e}; trying again every 2 s");
                        shared.set_port(true, "", &e);
                        last_err = e;
                    }
                    retry_at = Instant::now() + REOPEN_EVERY;
                }
            }
        }
        match rx.recv_timeout(Duration::from_millis(250)) {
            Ok(m) => {
                if let Some(p) = &port {
                    if let Err(e) = p.io().write_all(&m) {
                        warn!("network MIDI: console MIDI output: {e}; reopening");
                        shared.set_port(true, "", &e.to_string());
                        port = None;
                        retry_at = Instant::now() + REOPEN_EVERY;
                    }
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
}

fn from_console_thread(shared: &Shared, spec: &str, session: Option<&Session>) {
    let mut port: Option<Rawmidi> = None;
    let mut parser = StreamParser::default();
    let mut last_err = String::new();
    let mut retry_at = Instant::now();
    let mut buf = [0u8; 1024];
    while !shared.stop.load(Ordering::Relaxed) {
        if port.is_none() {
            if Instant::now() < retry_at {
                std::thread::sleep(Duration::from_millis(250));
                continue;
            }
            match open_port(spec, Direction::Capture) {
                Ok((p, dev)) => {
                    info!("network MIDI: sending the console's MIDI port {dev} to the network");
                    shared.set_port(false, &dev, "open");
                    last_err.clear();
                    parser = StreamParser::default();
                    port = Some(p);
                }
                Err(e) => {
                    if e != last_err {
                        warn!("network MIDI: {e}; trying again every 2 s");
                        shared.set_port(false, "", &e);
                        last_err = e;
                    }
                    retry_at = Instant::now() + REOPEN_EVERY;
                    continue;
                }
            }
        }
        let p = port.as_ref().unwrap();
        let mut batch: Vec<Vec<u8>> = vec![];
        let failed = match read_ready(p, &mut buf, &mut parser, &mut batch) {
            Ok(()) => None,
            Err(e) => Some(e),
        };
        for chunk in batch.chunks(BATCH) {
            if let Some(session) = session {
                session.send(chunk);
                shared.to_network.fetch_add(chunk.len() as u64, Ordering::Relaxed);
            }
            for m in chunk {
                shared.note_msg("from the console:", m);
            }
        }
        if let Some(e) = failed {
            warn!("network MIDI: console MIDI input: {e}; reopening");
            shared.set_port(false, "", &e);
            port = None;
            retry_at = Instant::now() + REOPEN_EVERY;
        }
    }
}

/// Waits up to 250 ms for input, then reads what is there into complete messages. More than
/// `buf` holds is picked up on the next call, which then does not wait.
pub(crate) fn read_ready(p: &Rawmidi, buf: &mut [u8], parser: &mut StreamParser, out: &mut Vec<Vec<u8>>) -> Result<(), String> {
    let mut fds = p.get().map_err(|e| e.to_string())?;
    if alsa::poll::poll(&mut fds, 250).map_err(|e| e.to_string())? == 0 {
        return Ok(());
    }
    let ev = p.revents(&fds).map_err(|e| e.to_string())?;
    if ev.intersects(Flags::ERR | Flags::HUP | Flags::NVAL) {
        return Err("the device went away".into());
    }
    match p.io().read(buf) {
        Ok(n) => {
            for &b in &buf[..n] {
                parser.push(b, &mut |m| out.push(m.to_vec()));
            }
            Ok(())
        }
        // The alsa crate passes EAGAIN on as a negative OS error, not as WouldBlock.
        Err(e) if e.kind() == ErrorKind::WouldBlock || e.raw_os_error().is_some_and(|c| c.abs() == libc::EAGAIN) => Ok(()),
        Err(e) => Err(e.to_string()),
    }
}

/// Splits a MIDI byte stream into complete messages: expands running status, collects SysEx
/// and passes real-time bytes through wherever they appear (also inside other messages).
#[derive(Default)]
pub(crate) struct StreamParser {
    /// Running status: the last channel message status byte.
    running: u8,
    msg: Vec<u8>,
    need: usize,
    sysex: Option<Vec<u8>>,
}

impl StreamParser {
    pub(crate) fn push(&mut self, b: u8, out: &mut impl FnMut(&[u8])) {
        if b >= 0xf8 {
            out(&[b]);
            return;
        }
        if let Some(sx) = &mut self.sysex {
            if b < 0x80 {
                if sx.len() < MAX_SYSEX {
                    sx.push(b);
                } else {
                    self.sysex = None; // too long: dropped
                }
                return;
            }
            let mut sx = self.sysex.take().unwrap();
            if b == 0xf7 {
                sx.push(b);
                out(&sx);
                return;
            }
            // Any other status byte ends an unterminated SysEx, which is dropped.
        }
        if b >= 0x80 {
            self.msg.clear();
            match b {
                0xf0 => {
                    self.running = 0;
                    self.sysex = Some(vec![b]);
                }
                0xf4 | 0xf5 | 0xf7 => self.running = 0, // undefined, or a stray end of SysEx
                0xf6 => {
                    self.running = 0;
                    out(&[b]);
                }
                _ => {
                    self.running = if b < 0xf0 { b } else { 0 };
                    self.msg.push(b);
                    self.need = message_len(b);
                }
            }
            return;
        }
        if self.msg.is_empty() {
            if self.running == 0 {
                return; // data without a status byte
            }
            self.msg.push(self.running);
            self.need = message_len(self.running);
        }
        self.msg.push(b);
        if self.msg.len() == self.need {
            out(&self.msg);
            self.msg.clear();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(bytes: &[u8]) -> Vec<Vec<u8>> {
        let mut p = StreamParser::default();
        let mut v = vec![];
        for &b in bytes {
            p.push(b, &mut |m| v.push(m.to_vec()));
        }
        v
    }

    #[test]
    fn splits_a_byte_stream_into_messages() {
        let got = parse(&[0x90, 60, 100, 62, 0, 0xc1, 5, 6, 0xf8, 0xb0, 7, 0xf8, 127, 0xf1, 0x23, 0x10]);
        let want: Vec<Vec<u8>> = vec![
            vec![0x90, 60, 100],
            vec![0x90, 62, 0], // running status
            vec![0xc1, 5],
            vec![0xc1, 6],
            vec![0xf8],
            vec![0xf8], // real-time inside a message
            vec![0xb0, 7, 127],
            vec![0xf1, 0x23],
            // 0x10: data after a system common message has no running status and is dropped
        ];
        assert_eq!(got, want);
    }

    #[test]
    fn collects_sysex_and_drops_broken_ones() {
        let got = parse(&[0xf0, 0x43, 0x10, 0xfe, 0x01, 0xf7, 0xf0, 0x00, 0x90, 60, 1, 0xf7, 0x05]);
        assert_eq!(got, vec![vec![0xfe], vec![0xf0, 0x43, 0x10, 0x01, 0xf7], vec![0x90, 60, 1]]);
    }

    #[test]
    fn settings_default_to_the_console_and_the_dante_name() {
        let mut c = Config::default();
        c.midi.name = " ".into();
        c.midi.device = String::new();
        let s = Settings::from(&c).unwrap();
        assert_eq!(s.name, "X32");
        assert_eq!(s.device, "hw:XUSB");
        c.midi.enabled = false;
        assert!(Settings::from(&c).is_none());
    }
}
