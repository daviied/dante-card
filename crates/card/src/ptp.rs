//! The Dante clock (PTPv1), run by `dante-card ptp` (dante-card-ptp.service).
//!
//! Inferno reads the media clock from a usrvclock socket ([`usrvclock::DEFAULT_SERVER_SOCKET_PATH`]).
//! This service owns that socket for good, so the Pi's Dante devices never see it go away, and
//! decides what goes into it:
//!
//! * **Following** (source `dante`): Statime follows the network's leader with the Pi 5's
//!   hardware timestamps and exports its clock to a private socket ([`STATIME_SOCKET`]); this
//!   service relays it.
//! * **Leading** (sources `pi` and `console`): Statime cannot lead in PTPv1, so this service
//!   does: two-step Sync + Follow_Up every 250 ms, answers to Delay_Req (software timestamps).
//!   The clock carries on from where the relayed one was, so the Pi's devices see no jump. With
//!   source `console` its rate is steered to the X32's USB clock, measured by the bridge's
//!   drift loop, so the bridge stops converting.
//!
//! `clock.mode = manual` uses `clock.source` (and announces the Pi as preferred leader when it
//! leads). `auto` picks `dante` if another leader is on the network, else `console` if the X32
//! is streaming, else `pi`; it announces stratum 254 so real Dante gear always wins, and a new
//! choice must hold for `clock.hold_s` before it is taken.

use std::collections::HashMap;
use std::ffi::CStr;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket};
use std::os::unix::net::UnixDatagram;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, Context, Result};
use dc_proto::config::{ClockMode, ClockSource, Config, CONFIG_PATH};
use log::{info, warn};
use serde_json::{json, Value};
use socket2::{Domain, Protocol, Socket, Type};
use usrvclock::ClockOverlay;

fn status_path() -> String {
    dc_proto::agent::status_path("ptp")
}
/// Where Statime exports its clock (`usrvclock-path` in statime.toml).
pub const STATIME_SOCKET: &str = "/run/statime/usrvclock";

const PTP_MCAST: Ipv4Addr = Ipv4Addr::new(224, 0, 1, 129);
const EVENT_PORT: u16 = 319;
const GENERAL_PORT: u16 = 320;

const CTRL_SYNC: u8 = 0;
const CTRL_DELAY_REQ: u8 = 1;
const CTRL_FOLLOW_UP: u8 = 2;
const CTRL_DELAY_RESP: u8 = 3;

const SYNC_LEN: usize = 124;
const FOLLOW_UP_LEN: usize = 52;
const DELAY_RESP_LEN: usize = 60;

/// log2 of our Sync interval when leading (-2 = 250 ms).
const LEADER_SYNC_LOG_INTERVAL: i8 = -2;
const SYNC_INTERVAL_NS: i64 = 250_000_000;
/// A leader that has been silent this long is forgotten.
const FOREIGN_TIMEOUT_NS: i64 = 3_000_000_000;
/// In auto mode, take over if no better leader was heard for this long.
const AUTO_TAKEOVER_NS: i64 = 4_000_000_000;
/// Statime's clock is relayed only while it is this fresh ...
const STATIME_FRESH_NS: i64 = 3_000_000_000;
/// ... and agrees with the leader's Follow_Up times to within this (Statime still settling
/// after a new leader appeared would otherwise make the Pi's devices jump twice).
const STATIME_SANE_NS: i64 = 2_000_000;
/// Console lock: share of the measured rate error corrected per second, the largest change per
/// second, and the range (Dante followers track slow changes easily).
const CONSOLE_GAIN: f64 = 0.01;
const CONSOLE_SLEW_PPM: f64 = 0.5;
/// The bridge's per-second rate figure moves by about 15 ppm (its loop's proportional part), so
/// it is averaged over this long first.
const CONSOLE_AVG_S: f64 = 60.0;
const MAX_FREQ: f64 = 300e-6;
/// The console counts as locked within this.
const CONSOLE_LOCKED_PPM: f64 = 3.0;

/// `CLOCK_MONOTONIC_RAW`, the clock Statime's virtual clock is based on.
fn now_ns() -> i64 {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: writes into the local timespec only.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC_RAW, &mut ts) };
    ts.tv_sec as i64 * 1_000_000_000 + ts.tv_nsec as i64
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Role {
    Listening,
    Follower,
    Leader,
}

impl Role {
    fn as_str(self) -> &'static str {
        match self {
            Role::Listening => "listening",
            Role::Follower => "follower",
            Role::Leader => "leader",
        }
    }
}

/// The parts of a PTPv1 Sync message that the best-master election looks at.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct GmProps {
    uuid: [u8; 6],
    port: u16,
    stratum: u8,
    identifier: [u8; 4],
    variance: i16,
    preferred: bool,
}

fn identifier_rank(id: &[u8; 4]) -> u8 {
    match id {
        b"ATOM" => 0,
        b"GPS\0" => 1,
        b"NTP\0" => 2,
        b"HAND" => 3,
        b"INIT" => 4,
        b"DFLT" => 5,
        _ => 6,
    }
}

impl GmProps {
    /// Election key of IEEE 1588-2002 (smaller is better).
    fn key(&self) -> (u8, u8, u8, i16, [u8; 6], u16) {
        (!self.preferred as u8, self.stratum, identifier_rank(&self.identifier), self.variance, self.uuid, self.port)
    }
    fn better_than(&self, other: &GmProps) -> bool {
        self.key() < other.key()
    }
}

fn fmt_uuid(u: &[u8; 6]) -> String {
    u.iter().map(|b| format!("{b:02x}")).collect::<Vec<_>>().join(":")
}

struct Foreign {
    props: GmProps,
    ip: Ipv4Addr,
    last_seen: i64,
    count: u32,
    /// Two-step Sync waiting for its Follow_Up: (sequence, receive time).
    pending: Option<(u16, i64)>,
    /// Leader time minus our underlying clock, from the last Sync (not delay-corrected).
    offset: Option<i64>,
}

struct Inner {
    me: GmProps,
    role: Role,
    /// What the Pi's Dante devices get.
    overlay: Option<ClockOverlay>,
    foreign: HashMap<[u8; 6], Foreign>,
    /// Statime's latest clock and when it arrived.
    statime: Option<(ClockOverlay, i64)>,
    relaying: bool,
}

impl Inner {
    fn best_foreign(&self, now: i64) -> Option<&Foreign> {
        self.foreign.values().filter(|f| now - f.last_seen < FOREIGN_TIMEOUT_NS && f.count >= 2).min_by_key(|f| f.props.key())
    }

    /// Overlay continuous with the current one at `now`, at a new frequency.
    fn rebased(&self, now: i64, freq: f64) -> ClockOverlay {
        let cur = self.overlay.expect("rebased without overlay");
        let l_now = cur.underlying_to_overlay_ns(now);
        ClockOverlay { clock_id: libc::CLOCK_MONOTONIC_RAW as i64, last_sync: now, shift: l_now.wrapping_sub(now), freq_scale: freq }
    }
}

fn mcast_socket(port: u16, iface: Ipv4Addr) -> Result<UdpSocket> {
    let s = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    // Statime has the same ports open (it sets SO_REUSEADDR too); multicast reaches both.
    s.set_reuse_address(true)?;
    s.bind(&SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, port)).into()).with_context(|| format!("cannot bind UDP port {port}"))?;
    s.join_multicast_v4(&PTP_MCAST, &iface).with_context(|| format!("cannot join PTP multicast on {iface}"))?;
    s.set_multicast_if_v4(&iface)?;
    // Statime on this Pi must not follow us: it would hand back our own clock.
    s.set_multicast_loop_v4(false)?;
    s.set_multicast_ttl_v4(1)?;
    s.set_read_timeout(Some(Duration::from_millis(200)))?;
    Ok(s.into())
}

fn be16(b: &[u8]) -> u16 {
    u16::from_be_bytes([b[0], b[1]])
}

fn read_ts(b: &[u8]) -> i64 {
    let s = u32::from_be_bytes(b[0..4].try_into().unwrap()) as i64;
    let n = u32::from_be_bytes(b[4..8].try_into().unwrap()) as i64;
    s * 1_000_000_000 + n
}

fn write_ts(b: &mut [u8], ns: i64) {
    let ns = ns.max(0);
    b[0..4].copy_from_slice(&((ns / 1_000_000_000) as u32).to_be_bytes());
    b[4..8].copy_from_slice(&((ns % 1_000_000_000) as u32).to_be_bytes());
}

fn write_header(buf: &mut [u8], me: &GmProps, event: bool, seq: u16, control: u8, assist: bool) {
    buf[..40].fill(0);
    buf[0..2].copy_from_slice(&1u16.to_be_bytes());
    buf[2..4].copy_from_slice(&1u16.to_be_bytes());
    buf[4..9].copy_from_slice(b"_DFLT");
    buf[20] = if event { 1 } else { 2 };
    buf[21] = 1; // Ethernet
    buf[22..28].copy_from_slice(&me.uuid);
    buf[28..30].copy_from_slice(&me.port.to_be_bytes());
    buf[30..32].copy_from_slice(&seq.to_be_bytes());
    buf[32] = control;
    if assist {
        buf[35] |= 1 << 3;
    }
}

fn build_sync(me: &GmProps, seq: u16, origin_ns: i64) -> [u8; SYNC_LEN] {
    let mut b = [0u8; SYNC_LEN];
    write_header(&mut b, me, true, seq, CTRL_SYNC, true);
    let c = &mut b[40..];
    write_ts(&mut c[0..8], origin_ns);
    c[13] = 1;
    c[14..20].copy_from_slice(&me.uuid);
    c[20..22].copy_from_slice(&me.port.to_be_bytes());
    c[22..24].copy_from_slice(&seq.to_be_bytes());
    c[27] = me.stratum;
    c[28..32].copy_from_slice(&me.identifier);
    c[34..36].copy_from_slice(&me.variance.to_be_bytes());
    c[37] = me.preferred as u8;
    c[43] = LEADER_SYNC_LOG_INTERVAL as u8;
    c[46..48].copy_from_slice(&me.variance.to_be_bytes());
    c[55] = me.stratum;
    c[56..60].copy_from_slice(&me.identifier);
    c[61] = 1;
    c[62..68].copy_from_slice(&me.uuid);
    c[70..72].copy_from_slice(&me.port.to_be_bytes());
    b
}

fn parse_gm(c: &[u8]) -> GmProps {
    GmProps {
        uuid: c[14..20].try_into().unwrap(),
        port: be16(&c[20..22]),
        stratum: c[27],
        identifier: c[28..32].try_into().unwrap(),
        variance: i16::from_be_bytes([c[34], c[35]]),
        preferred: c[37] != 0,
    }
}

fn set_realtime(priority: i32) {
    let param = libc::sched_param { sched_priority: priority };
    // SAFETY: changes the priority of the calling thread only.
    unsafe { libc::pthread_setschedparam(libc::pthread_self(), libc::SCHED_FIFO, &param) };
}

/// Name and IPv4 address of the Dante interface (`dante.interface`: a name or an address), or
/// of the interface with the default route.
fn interface(spec: Option<&str>) -> Option<(String, Ipv4Addr)> {
    let by_ip: Option<Ipv4Addr> = spec.and_then(|s| s.parse().ok());
    let name = match (spec, by_ip) {
        (Some(s), None) => Some(s.to_owned()),
        (None, _) => std::fs::read_to_string("/proc/net/route").ok()?.lines().skip(1).find_map(|l| {
            let mut f = l.split_whitespace();
            let iface = f.next()?;
            (f.next()? == "00000000").then(|| iface.to_owned())
        }),
        (Some(_), Some(_)) => None,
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
            if !a.ifa_addr.is_null() && (*a.ifa_addr).sa_family as i32 == libc::AF_INET {
                let n = CStr::from_ptr(a.ifa_name).to_string_lossy().into_owned();
                let ip = Ipv4Addr::from(u32::from_be((*(a.ifa_addr as *const libc::sockaddr_in)).sin_addr.s_addr));
                if name.as_deref() == Some(n.as_str()) || by_ip == Some(ip) {
                    found = Some((n, ip));
                    break;
                }
            }
            p = a.ifa_next;
        }
        libc::freeifaddrs(list);
        found
    }
}

fn mac_of(iface: &str) -> Option<[u8; 6]> {
    let text = std::fs::read_to_string(format!("/sys/class/net/{iface}/address")).ok()?;
    let bytes: Vec<u8> = text.trim().split(':').filter_map(|h| u8::from_str_radix(h, 16).ok()).collect();
    bytes.try_into().ok()
}

/// Receives Statime's clock. Statime keeps every registration, so we register again only when
/// its socket is new (Statime restarted) or after a long silence.
fn statime_client(inner: Arc<Mutex<Inner>>, running: Arc<AtomicBool>) {
    use std::os::unix::fs::MetadataExt;
    let local = PathBuf::from(format!("{}/ptp-client.{}", dc_proto::agent::RUN_DIR, std::process::id()));
    let _ = std::fs::remove_file(&local);
    let sock = loop {
        match UnixDatagram::bind(&local) {
            Ok(s) => break s,
            Err(e) => {
                warn!("PTP: cannot open a socket for Statime's clock: {e}");
                std::thread::sleep(Duration::from_secs(5));
                if !running.load(Ordering::Relaxed) {
                    return;
                }
            }
        }
    };
    let _ = sock.set_read_timeout(Some(Duration::from_millis(500)));
    let mut buf = [0u8; 64];
    let mut registered: Option<u64> = None;
    let mut last_rx = Instant::now();
    while running.load(Ordering::Relaxed) {
        let ino = std::fs::metadata(STATIME_SOCKET).map(|m| m.ino()).ok();
        if ino.is_some() && (ino != registered || last_rx.elapsed() > Duration::from_secs(60)) && sock.send_to(&[], STATIME_SOCKET).is_ok() {
            registered = ino;
            last_rx = Instant::now();
        }
        if let Ok(n) = sock.recv(&mut buf) {
            if let Some(ovl) = decode_overlay(&buf[..n]) {
                last_rx = Instant::now();
                inner.lock().unwrap().statime = Some((ovl, now_ns()));
            }
        }
    }
    let _ = std::fs::remove_file(&local);
}

/// The usrvclock wire format (version 1, native byte order).
fn decode_overlay(b: &[u8]) -> Option<ClockOverlay> {
    if b.len() < 40 || &b[0..2] != b"VC" || u16::from_ne_bytes([b[2], b[3]]) != 1 || u16::from_ne_bytes([b[6], b[7]]) & 1 == 0 {
        return None;
    }
    let i = |r: std::ops::Range<usize>| i64::from_ne_bytes(b[r].try_into().unwrap());
    Some(ClockOverlay { clock_id: i(8..16), last_sync: i(16..24), shift: i(24..32), freq_scale: f64::from_ne_bytes(b[32..40].try_into().unwrap()) })
}

/// The bridge's USB → Dante rate correction in ppm (positive: Dante's clock runs faster than the
/// console's), while the X32 is streaming. Its Dante → USB figure means the same but is about 7
/// times noisier (it follows the jittery USB playback delay).
fn console_error_ppm() -> Option<f64> {
    let v = dc_core::status::read(&dc_proto::agent::status_path("bridge"), 3000)?;
    if v["console"].as_str() != Some("streaming") {
        return None;
    }
    v["usb_to_dante"]["ppm"].as_f64()
}

/// The clock, saved every second so a restart carries on from it.
const SAVED_PATH: &str = "/run/dante-card/ptp-overlay";
/// A saved clock older than this is not used.
const SAVED_MAX_AGE: Duration = Duration::from_secs(30);

fn save_overlay(o: &ClockOverlay) {
    let text = format!("{} {} {} {:e}\n", o.clock_id, o.last_sync, o.shift, o.freq_scale);
    let tmp = format!("{SAVED_PATH}.tmp");
    if std::fs::write(&tmp, text).is_ok() {
        let _ = std::fs::rename(&tmp, SAVED_PATH);
    }
}

fn load_overlay() -> Option<ClockOverlay> {
    let age = std::fs::metadata(SAVED_PATH).ok()?.modified().ok()?.elapsed().ok()?;
    if age > SAVED_MAX_AGE {
        return None;
    }
    let text = std::fs::read_to_string(SAVED_PATH).ok()?;
    let f: Vec<&str> = text.split_whitespace().collect();
    let o = ClockOverlay { clock_id: f.first()?.parse().ok()?, last_sync: f.get(1)?.parse().ok()?, shift: f.get(2)?.parse().ok()?, freq_scale: f.get(3)?.parse().ok()? };
    (o.clock_id == libc::CLOCK_MONOTONIC_RAW as i64).then_some(o)
}

/// Inferno does not reconnect when the clock socket is replaced: its devices would keep the old
/// clock and miss every later change. So services that were already running when this one
/// (re)started are restarted, a short gap in their audio.
fn reconnect_clients() {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: writes into the local timespec only.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    let now_us = ts.tv_sec as u64 * 1_000_000 + ts.tv_nsec as u64 / 1000;
    for unit in ["dante-card-bridge.service", "dante-card-devices.service"] {
        let Ok(out) = std::process::Command::new("systemctl").args(["show", "-P", "ActiveEnterTimestampMonotonic", "--", unit]).output() else { continue };
        let since: u64 = String::from_utf8_lossy(&out.stdout).trim().parse().unwrap_or(0);
        let active = std::process::Command::new("systemctl").args(["is-active", "--quiet", unit]).status().is_ok_and(|s| s.success());
        if active && since > 0 && now_us.saturating_sub(since) > 2_000_000 {
            info!("PTP: restarting {unit} so it reads the new clock socket");
            let _ = std::process::Command::new("systemctl").args(["restart", "--no-block", unit]).status();
        }
    }
}

/// One second of the error average (starts from the first figure).
fn console_average(avg: Option<f64>, raw: f64) -> f64 {
    match avg {
        Some(a) => a + (raw - a) / CONSOLE_AVG_S,
        None => raw,
    }
}

/// One second of the console lock: the new frequency, given the averaged error.
fn console_step(freq: f64, error_ppm: f64) -> f64 {
    let delta = (CONSOLE_GAIN * error_ppm).clamp(-CONSOLE_SLEW_PPM, CONSOLE_SLEW_PPM) * 1e-6;
    // Dante faster than the console: slow Dante down.
    (freq - delta).clamp(-MAX_FREQ, MAX_FREQ)
}

/// Settings the service follows live.
#[derive(Clone, Copy, PartialEq, Debug)]
struct Want {
    mode: ClockMode,
    source: ClockSource,
    hold_ns: i64,
}

fn load_want(last: Want) -> Want {
    match Config::load(CONFIG_PATH) {
        Ok(c) => Want { mode: c.clock.mode, source: c.clock.source, hold_ns: c.clock.hold_s as i64 * 1_000_000_000 },
        Err(_) => last,
    }
}

/// Picks the active clock source.
struct Chooser {
    active: Option<ClockSource>,
    /// Auto mode: a different choice and since when it has been wanted.
    candidate: Option<(ClockSource, i64)>,
    started: i64,
}

impl Chooser {
    fn new(now: i64) -> Self {
        Self { active: None, candidate: None, started: now }
    }

    /// `leader`: another, better leader is on the network. `console`: the X32 is streaming.
    fn update(&mut self, now: i64, want: &Want, leader: bool, console: bool) -> Option<ClockSource> {
        if want.mode == ClockMode::Manual {
            self.active = Some(want.source);
            self.candidate = None;
            return self.active;
        }
        let pick = if leader {
            ClockSource::Dante
        } else if console {
            ClockSource::Console
        } else {
            ClockSource::Pi
        };
        match self.active {
            // At start: follow a leader at once, but listen a few seconds before leading.
            None => {
                if pick == ClockSource::Dante || now - self.started > AUTO_TAKEOVER_NS {
                    self.active = Some(pick);
                }
            }
            Some(a) if a == pick => self.candidate = None,
            Some(_) => match self.candidate {
                Some((c, since)) if c == pick => {
                    if now - since >= want.hold_ns {
                        self.active = Some(pick);
                        self.candidate = None;
                    }
                }
                _ => self.candidate = Some((pick, now)),
            },
        }
        self.active
    }
}

pub fn run(running: Arc<AtomicBool>) -> Result<()> {
    let cfg = Config::load(CONFIG_PATH).map_err(|e| anyhow!(e))?;
    let (iface, ip) = interface(cfg.network.interface.as_deref()).ok_or_else(|| anyhow!("no IPv4 address on the Dante interface"))?;
    let mac = mac_of(&iface).ok_or_else(|| anyhow!("no MAC address for {iface}"))?;
    let _ = std::fs::create_dir_all(dc_proto::agent::RUN_DIR);
    let event = Arc::new(mcast_socket(EVENT_PORT, ip)?);
    let general = Arc::new(mcast_socket(GENERAL_PORT, ip)?);
    let mut server = usrvclock::Server::new(PathBuf::from(usrvclock::DEFAULT_SERVER_SOCKET_PATH)).context("cannot open the clock socket")?;
    let mut want = load_want(Want { mode: cfg.clock.mode, source: cfg.clock.source, hold_ns: 10_000_000_000 });
    let me = GmProps { uuid: mac, port: 1, stratum: 254, identifier: *b"DFLT", variance: 0x7fff, preferred: false };
    let saved = load_overlay();
    if saved.is_some() {
        info!("PTP: carrying on with the clock saved before the restart");
    }
    let inner = Arc::new(Mutex::new(Inner { me, role: Role::Listening, overlay: saved, foreign: HashMap::new(), statime: None, relaying: false }));
    reconnect_clients();
    let general_dst = SocketAddr::V4(SocketAddrV4::new(PTP_MCAST, GENERAL_PORT));
    let event_dst = SocketAddr::V4(SocketAddrV4::new(PTP_MCAST, EVENT_PORT));
    info!("PTP: on {iface} ({ip}, id {}), mode {:?}, source {:?}", fmt_uuid(&mac), want.mode, want.source);

    let mut threads = vec![];
    // Event port: other leaders' Syncs, and Delay_Reqs to answer while we lead.
    {
        let (inner, stop, event, general) = (inner.clone(), running.clone(), event.clone(), general.clone());
        threads.push(std::thread::Builder::new().name("ptp-event".into()).spawn(move || {
            set_realtime(70);
            let mut buf = [0u8; 512];
            while stop.load(Ordering::Relaxed) {
                let Ok((len, src)) = event.recv_from(&mut buf) else { continue };
                let t_rx = now_ns();
                let b = &buf[..len];
                if len < 40 || be16(&b[0..2]) != 1 {
                    continue;
                }
                let uuid: [u8; 6] = b[22..28].try_into().unwrap();
                let seq = be16(&b[30..32]);
                let mut g = inner.lock().unwrap();
                if uuid == g.me.uuid {
                    continue;
                }
                match b[32] {
                    CTRL_SYNC if len >= SYNC_LEN => {
                        let props = parse_gm(&b[40..]);
                        let ip = match src {
                            SocketAddr::V4(a) => *a.ip(),
                            _ => Ipv4Addr::UNSPECIFIED,
                        };
                        let f = g.foreign.entry(uuid).or_insert(Foreign { props, ip, last_seen: t_rx, count: 0, pending: None, offset: None });
                        f.props = props;
                        f.ip = ip;
                        f.last_seen = t_rx;
                        f.count = f.count.saturating_add(1);
                        if b[35] & (1 << 3) != 0 {
                            f.pending = Some((seq, t_rx));
                        } else {
                            f.offset = Some(read_ts(&b[40..48]) - t_rx);
                        }
                    }
                    CTRL_DELAY_REQ if g.role == Role::Leader => {
                        let Some(ovl) = g.overlay else { continue };
                        let mut r = [0u8; DELAY_RESP_LEN];
                        write_header(&mut r, &g.me, false, seq, CTRL_DELAY_RESP, false);
                        write_ts(&mut r[40..48], ovl.underlying_to_overlay_ns(t_rx));
                        r[49] = b[21];
                        r[50..56].copy_from_slice(&uuid);
                        r[56..58].copy_from_slice(&b[28..30]);
                        r[58..60].copy_from_slice(&seq.to_be_bytes());
                        drop(g);
                        let _ = general.send_to(&r, general_dst);
                    }
                    _ => {}
                }
            }
        })?);
    }
    // General port: other leaders' Follow_Ups (their time, for the Statime check).
    {
        let (inner, stop, general) = (inner.clone(), running.clone(), general.clone());
        threads.push(std::thread::Builder::new().name("ptp-general".into()).spawn(move || {
            let mut buf = [0u8; 512];
            while stop.load(Ordering::Relaxed) {
                let Ok((len, _)) = general.recv_from(&mut buf) else { continue };
                let b = &buf[..len];
                if len < FOLLOW_UP_LEN || be16(&b[0..2]) != 1 || b[32] != CTRL_FOLLOW_UP {
                    continue;
                }
                let uuid: [u8; 6] = b[22..28].try_into().unwrap();
                let mut g = inner.lock().unwrap();
                if let Some(f) = g.foreign.get_mut(&uuid) {
                    if let Some((seq, t2)) = f.pending.take() {
                        if seq == be16(&b[42..44]) {
                            f.offset = Some(read_ts(&b[44..52]) - t2);
                        }
                    }
                }
            }
        })?);
    }
    {
        let (inner, running) = (inner.clone(), running.clone());
        threads.push(std::thread::Builder::new().name("ptp-statime".into()).spawn(move || statime_client(inner, running))?);
    }

    set_realtime(65);
    let mut chooser = Chooser::new(now_ns());
    let mut active: Option<ClockSource> = None;
    let mut console_streaming = false;
    let mut next_sync = 0i64;
    let mut sync_seq: u16 = 0;
    let mut next_second = Instant::now();
    let mut next_publish = 0i64;
    let mut console_error: Option<f64> = None;
    let mut raw_console: Option<f64> = None;
    while running.load(Ordering::Relaxed) {
        std::thread::sleep(Duration::from_millis(10));
        let now = now_ns();
        let second = Instant::now() >= next_second;
        if second {
            next_second = Instant::now() + Duration::from_secs(1);
            let w = load_want(want);
            if w != want {
                info!("PTP: mode {:?}, source {:?}", w.mode, w.source);
                want = w;
            }
            raw_console = console_error_ppm();
            console_streaming = raw_console.is_some();
        }
        let mut g = inner.lock().unwrap();
        // A manually chosen Pi clock should win over other leaders; in auto mode real Dante gear
        // always wins.
        g.me.preferred = want.mode == ClockMode::Manual && want.source != ClockSource::Dante;
        g.foreign.retain(|_, f| now - f.last_seen < 2 * FOREIGN_TIMEOUT_NS);
        let me = g.me;
        let best = g.best_foreign(now).map(|f| (f.props, f.offset));
        let better = best.filter(|(p, _)| p.better_than(&me));
        if second {
            let a = chooser.update(now, &want, better.is_some(), console_streaming);
            if a != active {
                info!("PTP: clock source {}", a.map_or("none yet", |s| s.as_str()));
                active = a;
            }
        }
        let role = match active {
            None => Role::Listening,
            Some(ClockSource::Dante) => {
                if best.is_some() {
                    Role::Follower
                } else {
                    Role::Listening
                }
            }
            Some(ClockSource::Pi | ClockSource::Console) => Role::Leader,
        };
        if role != g.role {
            match role {
                Role::Leader => info!("PTP: leading the network"),
                Role::Follower => info!("PTP: following {}", best.map(|(p, _)| fmt_uuid(&p.uuid)).unwrap_or_default()),
                Role::Listening => info!("PTP: no leader on the network"),
            }
            g.role = role;
        }

        if role == Role::Leader {
            if g.overlay.is_none() {
                let utc = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos() as i64);
                g.overlay = Some(ClockOverlay { clock_id: libc::CLOCK_MONOTONIC_RAW as i64, last_sync: now, shift: utc - now, freq_scale: 0.0 });
                info!("PTP: clock started from the system time");
            }
            if g.relaying {
                g.relaying = false;
                info!("PTP: the Pi's clock now runs on its own");
            }
            if second {
                let raw = raw_console.filter(|_| active == Some(ClockSource::Console));
                console_error = raw.map(|r| console_average(console_error, r));
                if let Some(e) = console_error {
                    let freq = console_step(g.overlay.unwrap().freq_scale, e);
                    g.overlay = Some(g.rebased(now, freq));
                }
            }
            if now >= next_sync {
                next_sync = now + SYNC_INTERVAL_NS;
                sync_seq = sync_seq.wrapping_add(1);
                let ovl = g.overlay.unwrap();
                drop(g);
                let sync = build_sync(&me, sync_seq, ovl.underlying_to_overlay_ns(now_ns()));
                let t_a = now_ns();
                let _ = event.send_to(&sync, event_dst);
                let t_b = now_ns();
                let mut f = [0u8; FOLLOW_UP_LEN];
                write_header(&mut f, &me, false, sync_seq, CTRL_FOLLOW_UP, false);
                f[42..44].copy_from_slice(&sync_seq.to_be_bytes());
                write_ts(&mut f[44..52], ovl.underlying_to_overlay_ns(t_a + (t_b - t_a) / 2));
                let _ = general.send_to(&f, general_dst);
                g = inner.lock().unwrap();
            }
        } else {
            console_error = None;
            // Relay Statime once it agrees with the leader; until then the clock carries on.
            let fresh = g.statime.filter(|&(_, t)| now - t < STATIME_FRESH_NS).map(|(o, _)| o);
            let sane = fresh.filter(|o| match best.and_then(|(_, off)| off) {
                Some(off) => (o.underlying_to_overlay_ns(now) - (now + off)).abs() < STATIME_SANE_NS,
                None => true,
            });
            if let Some(o) = sane {
                if !g.relaying {
                    info!("PTP: Pi devices follow Statime");
                    g.relaying = true;
                }
                g.overlay = Some(o);
            } else if g.relaying && fresh.is_none() {
                // Statime went quiet: carry on from its last clock.
                g.relaying = false;
            }
        }

        if now >= next_publish {
            next_publish = now + 100_000_000;
            if let Some(o) = g.overlay {
                server.send(o);
                if second {
                    save_overlay(&o);
                }
            }
        }
        if second {
            let devices: Vec<Value> = g
                .foreign
                .values()
                .filter(|f| now - f.last_seen < FOREIGN_TIMEOUT_NS)
                .map(|f| {
                    json!({
                        "id": fmt_uuid(&f.props.uuid),
                        "ip": f.ip.to_string(),
                        "stratum": f.props.stratum,
                        "preferred": f.props.preferred,
                        "better": f.props.better_than(&me),
                    })
                })
                .collect();
            let leader = match role {
                Role::Leader => Some(json!({ "id": fmt_uuid(&me.uuid), "ip": ip.to_string(), "self": true })),
                Role::Follower => best.and_then(|(p, _)| g.foreign.get(&p.uuid)).map(|f| json!({ "id": fmt_uuid(&f.props.uuid), "ip": f.ip.to_string(), "self": false })),
                Role::Listening => None,
            };
            let v = json!({
                "mode": want.mode,
                "manual_source": want.source,
                "active": active.map(|s| s.as_str()),
                "pending": chooser.candidate.map(|(s, since)| json!({
                    "source": s.as_str(),
                    "in_s": ((want.hold_ns - (now - since)).max(0) as f64 / 1e9).ceil(),
                })),
                "console_streaming": console_streaming,
                "role": role.as_str(),
                "leader": leader,
                "leaders": devices,
                "relaying_statime": g.relaying,
                "has_clock": g.overlay.is_some(),
                "freq_ppm": g.overlay.map_or(0.0, |o| o.freq_scale * 1e6),
                "console_error_ppm": console_error,
                "console_locked": console_error.is_some_and(|e| e.abs() < CONSOLE_LOCKED_PPM),
            });
            drop(g);
            dc_core::status::write(&status_path(), v);
        }
    }
    for t in threads {
        let _ = t.join();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn props(stratum: u8, uuid_last: u8) -> GmProps {
        GmProps { uuid: [0, 1, 2, 3, 4, uuid_last], port: 1, stratum, identifier: *b"DFLT", variance: 0, preferred: false }
    }

    #[test]
    fn election_order() {
        let ours = props(254, 9);
        let dante = props(4, 200);
        assert!(dante.better_than(&ours));
        let mut pref = props(254, 255);
        pref.preferred = true;
        assert!(pref.better_than(&dante), "a preferred leader wins");
        assert!(props(254, 1).better_than(&ours), "uuid breaks ties");
    }

    #[test]
    fn sync_roundtrip() {
        let me = props(254, 7);
        let b = build_sync(&me, 42, 1_700_000_000_123_456_789);
        assert_eq!(be16(&b[0..2]), 1);
        assert_eq!(b[32], CTRL_SYNC);
        assert!(b[35] & 8 != 0, "two-step");
        assert_eq!(be16(&b[30..32]), 42);
        assert_eq!(read_ts(&b[40..48]), 1_700_000_000_123_456_789);
        assert_eq!(parse_gm(&b[40..]), me);
    }

    #[test]
    fn overlay_wire_format() {
        let o = ClockOverlay { clock_id: 4, last_sync: 123, shift: -456, freq_scale: 1.5e-6 };
        let mut b = [0u8; 40];
        b[0..2].copy_from_slice(b"VC");
        b[2..4].copy_from_slice(&1u16.to_ne_bytes());
        b[6..8].copy_from_slice(&1u16.to_ne_bytes());
        b[8..16].copy_from_slice(&o.clock_id.to_ne_bytes());
        b[16..24].copy_from_slice(&o.last_sync.to_ne_bytes());
        b[24..32].copy_from_slice(&o.shift.to_ne_bytes());
        b[32..40].copy_from_slice(&o.freq_scale.to_ne_bytes());
        assert_eq!(decode_overlay(&b), Some(o));
        assert_eq!(decode_overlay(&b[..39]), None);
    }

    fn want(mode: ClockMode, source: ClockSource) -> Want {
        Want { mode, source, hold_ns: 10 * S }
    }

    const S: i64 = 1_000_000_000;

    #[test]
    fn manual_takes_the_chosen_source_at_once() {
        let mut c = Chooser::new(0);
        assert_eq!(c.update(S, &want(ClockMode::Manual, ClockSource::Pi), true, true), Some(ClockSource::Pi));
        assert_eq!(c.update(2 * S, &want(ClockMode::Manual, ClockSource::Dante), false, true), Some(ClockSource::Dante));
    }

    #[test]
    fn auto_listens_first_then_holds_changes() {
        let auto = want(ClockMode::Auto, ClockSource::Console);
        let mut c = Chooser::new(0);
        // Nobody on the network: listen for a few seconds, then lead on the console clock.
        assert_eq!(c.update(S, &auto, false, true), None);
        assert_eq!(c.update(5 * S, &auto, false, true), Some(ClockSource::Console));
        // The console goes away: the Pi's own clock, but only after the hold time.
        assert_eq!(c.update(6 * S, &auto, false, false), Some(ClockSource::Console));
        assert_eq!(c.update(15 * S, &auto, false, false), Some(ClockSource::Console));
        assert_eq!(c.update(16 * S, &auto, false, false), Some(ClockSource::Pi));
        // A short blip of another leader does not switch.
        assert_eq!(c.update(17 * S, &auto, true, false), Some(ClockSource::Pi));
        assert_eq!(c.update(18 * S, &auto, false, false), Some(ClockSource::Pi));
        assert!(c.candidate.is_none());
        // A leader that stays wins after the hold.
        assert_eq!(c.update(20 * S, &auto, true, false), Some(ClockSource::Pi));
        assert_eq!(c.update(30 * S, &auto, true, false), Some(ClockSource::Dante));
    }

    #[test]
    fn auto_follows_a_leader_at_start_without_waiting() {
        let mut c = Chooser::new(0);
        assert_eq!(c.update(S, &want(ClockMode::Auto, ClockSource::Pi), true, true), Some(ClockSource::Dante));
    }

    /// The console lock converges against the bridge's measured error without overshoot.
    #[test]
    fn console_lock_converges() {
        // Console 172 ppm slower than the Pi's free-running clock.
        // The bridge reports it with about 15 ppm (sd) of noise each second, as measured on the Pi.
        let console = -172e-6;
        let mut freq = 0.0;
        let mut avg = None;
        let mut seed = 7u32;
        let mut worst_late = 0.0f64;
        for i in 0..1800 {
            seed = seed.wrapping_mul(1103515245).wrapping_add(12345);
            let noise = ((seed >> 8) % 51) as f64 - 25.0;
            let e = console_average(avg, (freq - console) * 1e6 + noise);
            avg = Some(e);
            let next = console_step(freq, e);
            assert!((next - freq).abs() <= CONSOLE_SLEW_PPM * 1e-6 + 1e-12, "slew limit");
            freq = next;
            if i > 900 {
                worst_late = worst_late.max((freq - console).abs() * 1e6);
            }
        }
        assert!(worst_late < 4.0, "within {worst_late:.2} ppm after 15 min");
    }
}
