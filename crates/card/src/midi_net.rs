//! An AppleMIDI session on two UDP ports: accepts invitations from other RTP-MIDI devices,
//! invites the configured ones, keeps the clock sync going and moves MIDI both ways.
//!
//! Every connected peer gets every message sent with [`Session::send`]; whatever any peer
//! sends arrives at the handler given to [`Session::start`]. Peers that invited us are
//! dropped after 90 s of silence (initiators sync every 10 s). Peers we invite are synced by
//! us and invited again when they stop answering, so a console that is switched off and on
//! comes back by itself.

use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::io;
use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use log::{debug, info, warn};
use serde::Serialize;

use crate::rtpmidi::{self, Decoder, RtpHeader, SessionPacket, MAX_LIST};

const TICK: Duration = Duration::from_millis(50);
const INVITE_EVERY: Duration = Duration::from_secs(1);
const INVITE_SLOW: Duration = Duration::from_secs(10);
const FAST_INVITES: u32 = 10;
const SYNC_FAST: Duration = Duration::from_millis(1500);
const SYNC_EVERY: Duration = Duration::from_secs(10);
const FAST_SYNCS: u32 = 6;
const MAX_UNANSWERED_SYNCS: u32 = 4;
const INCOMING_TIMEOUT: Duration = Duration::from_secs(90);
const FEEDBACK_EVERY: Duration = Duration::from_secs(1);
/// How far past the requested port to look for a free pair.
const PORT_SEARCH: u16 = 100;

pub struct SessionConfig {
    /// Name other devices show for this session.
    pub name: String,
    pub bind: Ipv4Addr,
    /// Control port; data is on `port + 1`. If the pair is taken, the next free even pair
    /// up to 100 ports higher is used (see [`Session::port`]).
    pub port: u16,
    /// Control ports of sessions to invite.
    pub connect: Vec<SocketAddr>,
}

/// The peer a message came from.
#[derive(Clone, Debug)]
pub struct PeerRef {
    pub ssrc: u32,
    pub name: String,
}

pub type MidiHandler = Box<dyn Fn(&PeerRef, &[u8]) + Send + Sync>;

#[derive(Clone, Debug, Serialize)]
pub struct PeerStatus {
    pub name: String,
    /// Control address (IP:port).
    pub addr: String,
    /// True if this session invited the peer (`connect`), false if it invited us.
    pub outgoing: bool,
    /// "connected", "inviting", "no answer" or "rejected".
    pub state: String,
    /// Half the sync round trip, once measured.
    pub latency_ms: Option<f64>,
    /// MIDI messages received from / sent to this peer.
    pub received: u64,
    pub sent: u64,
    /// RTP packets that never arrived (gaps in the sequence numbers).
    pub lost: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    InvitingControl,
    InvitingData,
    Connected,
    Rejected,
}

struct Peer {
    ssrc: u32,
    name: String,
    ctrl: SocketAddr,
    data: SocketAddr,
    outgoing: bool,
    token: u32,
    state: State,
    tries: u32,
    next: Instant,
    heard: Instant,
    syncs: u32,
    unanswered: u32,
    latency_ms: Option<f64>,
    rx_seq: Option<u16>,
    tx_seq: u16,
    feedback_due: bool,
    received: u64,
    sent: u64,
    lost: u64,
    decoder: Decoder,
}

impl Peer {
    fn new(ctrl: SocketAddr, outgoing: bool, token: u32) -> Self {
        let now = Instant::now();
        Self {
            ssrc: 0,
            name: String::new(),
            ctrl,
            data: SocketAddr::new(ctrl.ip(), ctrl.port().wrapping_add(1)),
            outgoing,
            token,
            state: State::InvitingControl,
            tries: 0,
            next: now,
            heard: now,
            syncs: 0,
            unanswered: 0,
            latency_ms: None,
            rx_seq: None,
            tx_seq: random() as u16,
            feedback_due: false,
            received: 0,
            sent: 0,
            lost: 0,
            decoder: Decoder::default(),
        }
    }

    fn label(&self) -> String {
        if self.name.is_empty() {
            self.ctrl.to_string()
        } else {
            format!("{} ({})", self.name, self.ctrl)
        }
    }

    /// Back to inviting (outgoing peers) after the session was lost or ended.
    fn reset(&mut self, delay: Duration) {
        *self = Peer { token: random(), next: Instant::now() + delay, ..Peer::new(self.ctrl, true, 0) };
    }
}

fn random() -> u32 {
    let mut h = RandomState::new().build_hasher();
    h.write_u128(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos());
    h.write_u32(std::process::id());
    h.finish() as u32
}

struct Inner {
    name: String,
    ssrc: u32,
    ctrl: UdpSocket,
    data: UdpSocket,
    port: u16,
    epoch: Instant,
    peers: Mutex<Vec<Peer>>,
    stop: AtomicBool,
    handler: MidiHandler,
}

pub struct Session {
    inner: Arc<Inner>,
    threads: Mutex<Vec<JoinHandle<()>>>,
}

fn bind_pair(ip: Ipv4Addr, port: u16) -> io::Result<(UdpSocket, UdpSocket, u16)> {
    let mut first_err = None;
    let mut p = port;
    while p <= port.saturating_add(PORT_SEARCH) && p < u16::MAX {
        match UdpSocket::bind((ip, p)).and_then(|c| Ok((c, UdpSocket::bind((ip, p + 1))?))) {
            Ok((c, d)) => return Ok((c, d, p)),
            Err(e) => first_err = first_err.or(Some(e)),
        }
        let Some(next) = p.checked_add(2) else { break };
        p = next;
    }
    Err(first_err.unwrap_or_else(|| io::Error::new(io::ErrorKind::AddrInUse, "no free port pair")))
}

impl Session {
    pub fn start(cfg: SessionConfig, handler: MidiHandler) -> io::Result<Arc<Session>> {
        let (ctrl, data, port) = bind_pair(cfg.bind, cfg.port)?;
        if port != cfg.port {
            warn!("network MIDI: UDP {}-{} are in use by another program; using {port}-{}", cfg.port, cfg.port + 1, port + 1);
        }
        for s in [&ctrl, &data] {
            s.set_read_timeout(Some(Duration::from_millis(200)))?;
        }
        let peers = cfg.connect.iter().map(|&a| Peer::new(a, true, random())).collect();
        let inner = Arc::new(Inner {
            name: cfg.name,
            ssrc: random(),
            ctrl,
            data,
            port,
            epoch: Instant::now(),
            peers: Mutex::new(peers),
            stop: AtomicBool::new(false),
            handler,
        });
        let mut threads = vec![];
        for (name, is_data) in [("midi-ctrl", false), ("midi-data", true)] {
            let inner = inner.clone();
            threads.push(std::thread::Builder::new().name(name.into()).spawn(move || inner.receive(is_data))?);
        }
        {
            let inner = inner.clone();
            threads.push(std::thread::Builder::new().name("midi-timer".into()).spawn(move || inner.timer())?);
        }
        info!("network MIDI session \"{}\" on UDP {port}-{}", inner.name, port + 1);
        Ok(Arc::new(Session { inner, threads: Mutex::new(threads) }))
    }

    /// The control port actually used.
    pub fn port(&self) -> u16 {
        self.inner.port
    }

    pub fn name(&self) -> &str {
        &self.inner.name
    }

    /// Sends complete MIDI messages to every connected peer.
    pub fn send(&self, msgs: &[Vec<u8>]) {
        self.inner.send(None, msgs);
    }

    /// Sends complete MIDI messages to one peer.
    pub fn send_to(&self, ssrc: u32, msgs: &[Vec<u8>]) {
        self.inner.send(Some(ssrc), msgs);
    }

    pub fn peers(&self) -> Vec<PeerStatus> {
        self.inner
            .peers
            .lock()
            .unwrap()
            .iter()
            .map(|p| PeerStatus {
                name: p.name.clone(),
                addr: p.ctrl.to_string(),
                outgoing: p.outgoing,
                state: match p.state {
                    State::Connected => "connected",
                    State::Rejected => "rejected",
                    _ if p.tries > FAST_INVITES => "no answer",
                    _ => "inviting",
                }
                .into(),
                latency_ms: p.latency_ms,
                received: p.received,
                sent: p.sent,
                lost: p.lost,
            })
            .collect()
    }

    /// Says goodbye to every peer and stops the threads.
    pub fn stop(&self) {
        let inner = &self.inner;
        for p in inner.peers.lock().unwrap().iter().filter(|p| p.state == State::Connected) {
            let by = SessionPacket::End { token: p.token, ssrc: inner.ssrc }.encode();
            let _ = inner.ctrl.send_to(&by, p.ctrl);
        }
        inner.stop.store(true, Ordering::SeqCst);
        for t in self.threads.lock().unwrap().drain(..) {
            let _ = t.join();
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if !self.inner.stop.load(Ordering::SeqCst) {
            self.stop();
        }
    }
}

impl Inner {
    /// Clock in 100 us units, as AppleMIDI timestamps use.
    fn now(&self) -> u64 {
        (self.epoch.elapsed().as_micros() / 100) as u64
    }

    fn send_session(&self, data: bool, p: &SessionPacket, to: SocketAddr) {
        let sock = if data { &self.data } else { &self.ctrl };
        if let Err(e) = sock.send_to(&p.encode(), to) {
            debug!("network MIDI: cannot send to {to}: {e}");
        }
    }

    fn send(&self, only: Option<u32>, msgs: &[Vec<u8>]) {
        let lists = rtpmidi::midi_lists(msgs.iter().map(|m| m.as_slice()), MAX_LIST);
        if lists.is_empty() {
            return;
        }
        let ts = self.now() as u32;
        let mut peers = self.peers.lock().unwrap();
        for p in peers.iter_mut().filter(|p| p.state == State::Connected && only.map_or(true, |s| s == p.ssrc)) {
            for l in &lists {
                let pkt = rtpmidi::encode_packet(&RtpHeader { seq: p.tx_seq, timestamp: ts, ssrc: self.ssrc }, l);
                p.tx_seq = p.tx_seq.wrapping_add(1);
                if let Err(e) = self.data.send_to(&pkt, p.data) {
                    debug!("network MIDI: cannot send to {}: {e}", p.data);
                }
            }
            p.sent += msgs.len() as u64;
        }
    }

    fn receive(&self, is_data: bool) {
        let sock = if is_data { &self.data } else { &self.ctrl };
        let mut buf = vec![0u8; 65536];
        while !self.stop.load(Ordering::Relaxed) {
            let (n, from) = match sock.recv_from(&mut buf) {
                Ok(r) => r,
                // timeouts, and on Windows the ICMP "port unreachable" of an earlier send
                Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut | io::ErrorKind::ConnectionReset) => {
                    continue;
                }
                Err(e) => {
                    warn!("network MIDI: receive failed: {e}");
                    std::thread::sleep(Duration::from_millis(100));
                    continue;
                }
            };
            let pkt = &buf[..n];
            if let Some(sp) = SessionPacket::parse(pkt) {
                self.on_session(is_data, sp, from);
            } else if is_data {
                self.on_midi(pkt, from);
            }
        }
    }

    fn on_midi(&self, pkt: &[u8], from: SocketAddr) {
        let Some((h, section)) = rtpmidi::parse_packet(pkt) else { return };
        let mut msgs: Vec<Vec<u8>> = vec![];
        let peer = {
            let mut peers = self.peers.lock().unwrap();
            let Some(p) = peers.iter_mut().find(|p| p.state == State::Connected && p.ssrc == h.ssrc) else {
                debug!("network MIDI: packet from {from}, which has no session");
                return;
            };
            if let Some(last) = p.rx_seq {
                let gap = h.seq.wrapping_sub(last).wrapping_sub(1);
                if gap > 0 && gap < 0x8000 {
                    p.lost += gap as u64;
                } else if gap >= 0x8000 {
                    return; // late duplicate or reordered packet
                }
            }
            p.rx_seq = Some(h.seq);
            p.feedback_due = true;
            p.heard = Instant::now();
            p.decoder.decode(&section, &mut |m| msgs.push(m.to_vec()));
            p.received += msgs.len() as u64;
            PeerRef { ssrc: p.ssrc, name: p.name.clone() }
        };
        for m in &msgs {
            (self.handler)(&peer, m);
        }
    }

    fn on_session(&self, is_data: bool, sp: SessionPacket, from: SocketAddr) {
        let mut peers = self.peers.lock().unwrap();
        let now = Instant::now();
        match sp {
            SessionPacket::Invitation { token, ssrc, name } => {
                let accept = SessionPacket::Accept { token, ssrc: self.ssrc, name: self.name.clone() };
                if !is_data {
                    // a new session; an older one from the same peer is replaced
                    peers.retain(|p| p.outgoing || p.ssrc != ssrc);
                    let mut p = Peer::new(from, false, token);
                    p.ssrc = ssrc;
                    p.name = name;
                    p.state = State::InvitingData;
                    peers.push(p);
                    self.send_session(false, &accept, from);
                    return;
                }
                let idx = peers.iter().position(|p| !p.outgoing && p.ssrc == ssrc);
                let p = match idx {
                    Some(i) => &mut peers[i],
                    None => {
                        // data invitation without a control one: accept it all the same
                        let ctrl = SocketAddr::new(from.ip(), from.port().wrapping_sub(1));
                        let mut p = Peer::new(ctrl, false, token);
                        p.ssrc = ssrc;
                        p.name = name;
                        peers.push(p);
                        peers.last_mut().unwrap()
                    }
                };
                p.data = from;
                p.heard = now;
                if p.state != State::Connected {
                    p.state = State::Connected;
                    info!("network MIDI: {} connected", p.label());
                }
                self.send_session(true, &accept, from);
            }
            SessionPacket::Accept { token, ssrc, name } => {
                let Some(p) = peers.iter_mut().find(|p| p.outgoing && p.token == token) else { return };
                p.ssrc = ssrc;
                p.name = name;
                p.heard = now;
                match (p.state, is_data) {
                    (State::InvitingControl, false) => {
                        p.state = State::InvitingData;
                        p.tries = 0;
                        p.next = now;
                    }
                    (State::InvitingData, true) => {
                        p.state = State::Connected;
                        p.data = from;
                        p.syncs = 0;
                        p.unanswered = 0;
                        p.next = now;
                        info!("network MIDI: connected to {}", p.label());
                    }
                    _ => {}
                }
            }
            SessionPacket::Reject { token, .. } => {
                let Some(p) = peers.iter_mut().find(|p| p.outgoing && p.token == token) else { return };
                if p.state != State::Rejected {
                    warn!("network MIDI: {} rejected the invitation; trying again in 10 s", p.label());
                }
                p.state = State::Rejected;
                p.next = now + INVITE_SLOW;
            }
            SessionPacket::End { ssrc, .. } => {
                for p in peers.iter_mut().filter(|p| p.ssrc == ssrc && p.ssrc != 0) {
                    info!("network MIDI: {} ended the session", p.label());
                    if p.outgoing {
                        p.reset(Duration::from_secs(2));
                    } else {
                        p.ssrc = 0;
                    }
                }
                peers.retain(|p| p.outgoing || p.ssrc != 0);
            }
            SessionPacket::Sync { ssrc, count, timestamps: mut ts } => {
                let Some(p) = peers.iter_mut().find(|p| p.ssrc == ssrc && p.state == State::Connected) else {
                    // A peer still syncing after we restarted; ending its session makes
                    // initiators invite again.
                    self.send_session(is_data, &SessionPacket::End { token: 0, ssrc: self.ssrc }, from);
                    return;
                };
                p.heard = now;
                let t = self.now();
                match count {
                    0 => {
                        ts[1] = t;
                        self.send_session(is_data, &SessionPacket::Sync { ssrc: self.ssrc, count: 1, timestamps: ts }, from);
                    }
                    1 => {
                        ts[2] = t;
                        self.send_session(is_data, &SessionPacket::Sync { ssrc: self.ssrc, count: 2, timestamps: ts }, from);
                        p.latency_ms = Some(t.saturating_sub(ts[0]) as f64 / 20.0);
                        p.unanswered = 0;
                    }
                    _ => p.latency_ms = Some(ts[2].saturating_sub(ts[0]) as f64 / 20.0),
                }
            }
            SessionPacket::Feedback { .. } => {}
        }
    }

    fn timer(&self) {
        let mut last_feedback = Instant::now();
        while !self.stop.load(Ordering::Relaxed) {
            std::thread::sleep(TICK);
            let now = Instant::now();
            let feedback = now.duration_since(last_feedback) >= FEEDBACK_EVERY;
            if feedback {
                last_feedback = now;
            }
            let mut peers = self.peers.lock().unwrap();
            for p in peers.iter_mut() {
                if feedback && p.feedback_due && p.state == State::Connected {
                    p.feedback_due = false;
                    if let Some(seq) = p.rx_seq {
                        self.send_session(false, &SessionPacket::Feedback { ssrc: self.ssrc, seq }, p.ctrl);
                    }
                }
                if !p.outgoing {
                    continue;
                }
                if now < p.next {
                    continue;
                }
                match p.state {
                    State::InvitingControl | State::InvitingData => {
                        let data = p.state == State::InvitingData;
                        let inv = SessionPacket::Invitation { token: p.token, ssrc: self.ssrc, name: self.name.clone() };
                        self.send_session(data, &inv, if data { p.data } else { p.ctrl });
                        p.tries += 1;
                        if p.tries == FAST_INVITES {
                            warn!("network MIDI: no answer from {}; still trying every 10 s", p.ctrl);
                        }
                        p.next = now + if p.tries < FAST_INVITES { INVITE_EVERY } else { INVITE_SLOW };
                    }
                    State::Rejected => {
                        p.state = State::InvitingControl;
                        p.tries = 0;
                    }
                    State::Connected => {
                        if p.unanswered >= MAX_UNANSWERED_SYNCS {
                            warn!("network MIDI: lost {}; inviting again", p.label());
                            let by = SessionPacket::End { token: p.token, ssrc: self.ssrc };
                            self.send_session(false, &by, p.ctrl);
                            p.reset(Duration::ZERO);
                            continue;
                        }
                        let ck = SessionPacket::Sync { ssrc: self.ssrc, count: 0, timestamps: [self.now(), 0, 0] };
                        self.send_session(true, &ck, p.data);
                        p.syncs += 1;
                        p.unanswered += 1;
                        p.next = now + if p.syncs < FAST_SYNCS { SYNC_FAST } else { SYNC_EVERY };
                    }
                }
            }
            let before = peers.len();
            peers.retain(|p| {
                let keep = p.outgoing || now.duration_since(p.heard) < INCOMING_TIMEOUT;
                if !keep {
                    info!("network MIDI: {} timed out", p.label());
                }
                keep
            });
            if peers.len() != before {
                debug!("network MIDI: {} peers", peers.len());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    fn session(name: &str, port: u16, connect: Vec<SocketAddr>) -> (Arc<Session>, mpsc::Receiver<(String, Vec<u8>)>) {
        let (tx, rx) = mpsc::channel();
        let tx = Mutex::new(tx);
        let s = Session::start(
            SessionConfig { name: name.into(), bind: Ipv4Addr::LOCALHOST, port, connect },
            Box::new(move |p, m| {
                let _ = tx.lock().unwrap().send((p.name.clone(), m.to_vec()));
            }),
        )
        .unwrap();
        (s, rx)
    }

    fn wait_for(what: &str, f: impl Fn() -> bool) {
        let t0 = Instant::now();
        while !f() {
            assert!(t0.elapsed() < Duration::from_secs(5), "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn connected(s: &Session) -> bool {
        s.peers().iter().any(|p| p.state == "connected")
    }

    #[test]
    fn two_sessions_exchange_midi_and_hang_up() {
        let (b, b_rx) = session("B", 25004, vec![]);
        let (a, a_rx) = session("A", 25104, vec![SocketAddr::from((Ipv4Addr::LOCALHOST, b.port()))]);
        wait_for("A connected", || connected(&a));
        wait_for("B connected", || connected(&b));
        assert_eq!(a.peers()[0].name, "B");
        assert!(a.peers()[0].outgoing && !b.peers()[0].outgoing);
        wait_for("clock sync", || a.peers()[0].latency_ms.is_some());

        let mut sx = vec![0xf0];
        sx.extend((0..3000).map(|i| (i % 100) as u8));
        sx.push(0xf7);
        let msgs = vec![vec![0x90, 60, 100], vec![0xb0, 1, 64], sx.clone(), vec![0xf8], vec![0x80, 60, 0]];
        a.send(&msgs);
        let got: Vec<_> = (0..msgs.len()).map(|_| b_rx.recv_timeout(Duration::from_secs(2)).unwrap()).collect();
        assert!(got.iter().all(|(from, _)| from == "A"));
        assert_eq!(got.into_iter().map(|(_, m)| m).collect::<Vec<_>>(), msgs);

        let ssrc_a = {
            // B answers on the one peer it has
            b.send(&[vec![0xc0, 7]]);
            let (from, m) = a_rx.recv_timeout(Duration::from_secs(2)).unwrap();
            assert_eq!((from.as_str(), m), ("B", vec![0xc0, 7]));
            b.inner.peers.lock().unwrap()[0].ssrc
        };
        b.send_to(ssrc_a.wrapping_add(1), &[vec![0xc0, 8]]);
        assert!(a_rx.recv_timeout(Duration::from_millis(200)).is_err(), "sent to another SSRC");
        assert_eq!(b.peers()[0].lost, 0);

        a.stop();
        wait_for("B to drop A", || b.peers().is_empty());
    }

    #[test]
    fn invites_again_after_the_peer_restarts() {
        let (b, _b_rx) = session("B", 25204, vec![]);
        let port = b.port();
        let (a, _a_rx) = session("A", 25304, vec![SocketAddr::from((Ipv4Addr::LOCALHOST, port))]);
        wait_for("connected", || connected(&a));
        b.stop();
        drop(b);
        wait_for("A notices", || !connected(&a));
        let (b2, _b2_rx) = session("B2", port, vec![]);
        assert_eq!(b2.port(), port);
        wait_for("reconnected", || a.peers().iter().any(|p| p.state == "connected" && p.name == "B2"));
    }

    #[test]
    fn busy_port_moves_to_the_next_pair() {
        let (a, _rx) = session("A", 25404, vec![]);
        let (b, _rx2) = session("B", 25404, vec![]);
        assert_eq!(a.port(), 25404);
        assert_eq!(b.port(), 25406);
    }
}
