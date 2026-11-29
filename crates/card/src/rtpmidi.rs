//! RTP-MIDI (RFC 6295) packets and the AppleMIDI session protocol, as spoken by macOS,
//! rtpMIDI on Windows, rtpmidid on Linux and many consoles and DAWs.
//!
//! A session uses two UDP ports: control (`port`) and data (`port + 1`). Session packets
//! start with `FF FF` and a two-letter command; MIDI travels as RTP packets (payload type
//! 0x61) on the data port. This module only builds and parses packets; [`crate::midi_net`]
//! runs sessions. The same file is in inferno-vsc; keep the two copies alike.
//!
//! Left out on purpose: the recovery journal. Received journals are skipped and none is sent
//! (J = 0), so a lost packet is not repaired. On a LAN that is rare, and the Arduino AppleMIDI
//! library works the same way with macOS and rtpMIDI.

pub const PROTOCOL_VERSION: u32 = 2;
pub const PAYLOAD_TYPE: u8 = 0x61;
/// Timestamps (RTP and clock sync) count in 100 us units.
pub const CLOCK_RATE: u64 = 10_000;
/// Largest MIDI list sent per packet, so a packet stays well below a 1500-byte MTU.
pub const MAX_LIST: usize = 1000;
/// Longest SysEx accepted (from the network or from a local MIDI port); longer ones are dropped.
pub const MAX_SYSEX: usize = 65536;

/// AppleMIDI session packets (control and data port).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SessionPacket {
    /// "IN": invitation.
    Invitation { token: u32, ssrc: u32, name: String },
    /// "OK": invitation accepted.
    Accept { token: u32, ssrc: u32, name: String },
    /// "NO": invitation rejected.
    Reject { token: u32, ssrc: u32 },
    /// "BY": end of session.
    End { token: u32, ssrc: u32 },
    /// "CK": clock synchronisation; `count` 0..=2 says how many timestamps are filled in.
    Sync { ssrc: u32, count: u8, timestamps: [u64; 3] },
    /// "RS": receiver feedback, the last RTP sequence number received.
    Feedback { ssrc: u32, seq: u16 },
}

pub fn is_session_packet(p: &[u8]) -> bool {
    p.len() >= 4 && p[0] == 0xff && p[1] == 0xff
}

fn be32(p: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(p.get(at..at + 4)?.try_into().ok()?))
}

fn be64(p: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_be_bytes(p.get(at..at + 8)?.try_into().ok()?))
}

impl SessionPacket {
    pub fn encode(&self) -> Vec<u8> {
        let mut b = vec![0xff, 0xff];
        let invite = |b: &mut Vec<u8>, cmd: &[u8; 2], token: u32, ssrc: u32, name: Option<&str>| {
            b.extend_from_slice(cmd);
            b.extend_from_slice(&PROTOCOL_VERSION.to_be_bytes());
            b.extend_from_slice(&token.to_be_bytes());
            b.extend_from_slice(&ssrc.to_be_bytes());
            if let Some(n) = name {
                b.extend_from_slice(n.as_bytes());
                b.push(0);
            }
        };
        match self {
            Self::Invitation { token, ssrc, name } => invite(&mut b, b"IN", *token, *ssrc, Some(name)),
            Self::Accept { token, ssrc, name } => invite(&mut b, b"OK", *token, *ssrc, Some(name)),
            Self::Reject { token, ssrc } => invite(&mut b, b"NO", *token, *ssrc, None),
            Self::End { token, ssrc } => invite(&mut b, b"BY", *token, *ssrc, None),
            Self::Sync { ssrc, count, timestamps } => {
                b.extend_from_slice(b"CK");
                b.extend_from_slice(&ssrc.to_be_bytes());
                b.extend_from_slice(&[*count, 0, 0, 0]);
                for t in timestamps {
                    b.extend_from_slice(&t.to_be_bytes());
                }
            }
            Self::Feedback { ssrc, seq } => {
                b.extend_from_slice(b"RS");
                b.extend_from_slice(&ssrc.to_be_bytes());
                b.extend_from_slice(&seq.to_be_bytes());
                b.extend_from_slice(&[0, 0]);
            }
        }
        b
    }

    pub fn parse(p: &[u8]) -> Option<Self> {
        if !is_session_packet(p) {
            return None;
        }
        let name = || {
            let raw = p.get(16..).unwrap_or(&[]);
            let end = raw.iter().position(|&c| c == 0).unwrap_or(raw.len());
            String::from_utf8_lossy(&raw[..end]).into_owned()
        };
        let cmd = &p[2..4];
        Some(match cmd {
            b"IN" | b"OK" | b"NO" | b"BY" => {
                // the version is not checked: every implementation sends 2
                let (token, ssrc) = (be32(p, 8)?, be32(p, 12)?);
                match cmd {
                    b"IN" => Self::Invitation { token, ssrc, name: name() },
                    b"OK" => Self::Accept { token, ssrc, name: name() },
                    b"NO" => Self::Reject { token, ssrc },
                    _ => Self::End { token, ssrc },
                }
            }
            b"CK" => Self::Sync {
                ssrc: be32(p, 4)?,
                count: *p.get(8)?,
                timestamps: [be64(p, 12)?, be64(p, 20)?, be64(p, 28)?],
            },
            b"RS" => Self::Feedback { ssrc: be32(p, 4)?, seq: u16::from_be_bytes(p.get(8..10)?.try_into().ok()?) },
            _ => return None,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RtpHeader {
    pub seq: u16,
    pub timestamp: u32,
    pub ssrc: u32,
}

/// The MIDI command section of a received packet.
#[derive(Debug, PartialEq, Eq)]
pub struct CommandSection<'a> {
    /// Z flag: the first command has a delta time in front of it.
    pub first_delta: bool,
    /// J flag: a recovery journal follows (and is ignored).
    pub journal: bool,
    pub list: &'a [u8],
}

/// Builds one RTP-MIDI packet around a MIDI list made by [`midi_lists`].
pub fn encode_packet(h: &RtpHeader, list: &[u8]) -> Vec<u8> {
    debug_assert!(list.len() < 4096);
    let mut b = Vec::with_capacity(14 + list.len());
    // The RFC sets the marker bit when the command section is not empty, but some receivers
    // compare the second byte with 0x61 exactly, and Apple's own sessions leave it clear.
    b.extend_from_slice(&[0x80, PAYLOAD_TYPE]);
    b.extend_from_slice(&h.seq.to_be_bytes());
    b.extend_from_slice(&h.timestamp.to_be_bytes());
    b.extend_from_slice(&h.ssrc.to_be_bytes());
    if list.len() <= 15 {
        b.push(list.len() as u8);
    } else {
        b.push(0x80 | (list.len() >> 8) as u8);
        b.push(list.len() as u8);
    }
    b.extend_from_slice(list);
    b
}

/// Parses an RTP-MIDI packet. Returns `None` for anything else.
pub fn parse_packet(p: &[u8]) -> Option<(RtpHeader, CommandSection<'_>)> {
    if p.len() < 13 || p[0] >> 6 != 2 || p[1] & 0x7f != PAYLOAD_TYPE {
        return None;
    }
    let mut end = p.len();
    if p[0] & 0x20 != 0 {
        // padding: the last byte says how much
        end = end.checked_sub(*p.last()? as usize)?;
    }
    let mut at = 12 + 4 * (p[0] & 0x0f) as usize;
    if p[0] & 0x10 != 0 {
        // header extension: 16-bit profile, 16-bit length in words
        let words = u16::from_be_bytes(p.get(at + 2..at + 4)?.try_into().ok()?) as usize;
        at += 4 + 4 * words;
    }
    let h = RtpHeader {
        seq: u16::from_be_bytes([p[2], p[3]]),
        timestamp: be32(p, 4)?,
        ssrc: be32(p, 8)?,
    };
    let flags = *p.get(at)?;
    let len = if flags & 0x80 != 0 {
        let lo = *p.get(at + 1)? as usize;
        at += 2;
        ((flags as usize & 0x0f) << 8) | lo
    } else {
        at += 1;
        flags as usize & 0x0f
    };
    let list = p.get(at..at + len).filter(|_| at + len <= end)?;
    Some((h, CommandSection { first_delta: flags & 0x20 != 0, journal: flags & 0x40 != 0, list }))
}

/// Length of a MIDI message from its status byte, or 0 for SysEx (variable length).
pub fn message_len(status: u8) -> usize {
    match status {
        0x80..=0xbf | 0xe0..=0xef => 3,
        0xc0..=0xdf => 2,
        0xf1 | 0xf3 => 2,
        0xf2 => 3,
        0xf0 | 0xf7 => 0,
        _ => 1,
    }
}

/// Packs complete MIDI messages into MIDI lists of at most `max` bytes, one per packet,
/// without delta times. A SysEx that does not fit goes into segments (`F0..F0`, `F7..F0`,
/// `F7..F7`) of its own. Messages that are not valid MIDI are dropped.
pub fn midi_lists<'a>(msgs: impl IntoIterator<Item = &'a [u8]>, max: usize) -> Vec<Vec<u8>> {
    let mut out: Vec<Vec<u8>> = vec![];
    let mut cur: Vec<u8> = vec![];
    let flush = |cur: &mut Vec<u8>, out: &mut Vec<Vec<u8>>| {
        if !cur.is_empty() {
            out.push(std::mem::take(cur));
        }
    };
    for m in msgs {
        let Some(&status) = m.first() else { continue };
        let valid = status >= 0x80
            && m[1..].iter().all(|&b| b < 0x80 || (status == 0xf0 && b == 0xf7 && m.len() > 1))
            && match message_len(status) {
                0 => status == 0xf0 && m.len() >= 2 && m[m.len() - 1] == 0xf7 && m[1..m.len() - 1].iter().all(|&b| b < 0x80),
                n => m.len() == n,
            };
        if !valid {
            continue;
        }
        let need = if cur.is_empty() { m.len() } else { m.len() + 1 };
        if cur.len() + need <= max {
            if !cur.is_empty() {
                cur.push(0); // delta time 0
            }
            cur.extend_from_slice(m);
            continue;
        }
        flush(&mut cur, &mut out);
        if m.len() <= max {
            cur.extend_from_slice(m);
            continue;
        }
        let payload = &m[1..m.len() - 1];
        let chunks: Vec<&[u8]> = payload.chunks(max - 2).collect();
        for (i, c) in chunks.iter().enumerate() {
            let mut seg = Vec::with_capacity(c.len() + 2);
            seg.push(if i == 0 { 0xf0 } else { 0xf7 });
            seg.extend_from_slice(c);
            seg.push(if i + 1 == chunks.len() { 0xf7 } else { 0xf0 });
            out.push(seg);
        }
    }
    flush(&mut cur, &mut out);
    out
}

/// Turns received MIDI lists into complete MIDI messages: resolves running status and joins
/// SysEx segments. Keep one per sending peer, since a SysEx can span packets.
#[derive(Default)]
pub struct Decoder {
    sysex: Vec<u8>,
    in_sysex: bool,
}

impl Decoder {
    /// Calls `out` with each complete message in the list. Stops at the first malformed byte.
    pub fn decode(&mut self, s: &CommandSection, out: &mut impl FnMut(&[u8])) {
        let l = s.list;
        let mut i = 0;
        let mut first = true;
        let mut running: Option<u8> = None;
        while i < l.len() {
            if !first || s.first_delta {
                // delta time: 1 to 4 bytes, high bit = more follow
                let mut n = 0;
                while n < 4 && i < l.len() && l[i] & 0x80 != 0 {
                    i += 1;
                    n += 1;
                }
                i += 1;
                if i >= l.len() {
                    return;
                }
            }
            first = false;
            let b = l[i];
            match b {
                0xf0 | 0xf7 => {
                    let Some(rel) = l[i + 1..].iter().position(|&c| c >= 0x80 && c < 0xf8) else { return };
                    let j = i + 1 + rel;
                    let mut data: Vec<u8> = Vec::new();
                    for &c in &l[i + 1..j] {
                        if c >= 0xf8 {
                            out(&[c]); // real-time byte inside the SysEx
                        } else {
                            data.push(c);
                        }
                    }
                    let end = l[j];
                    if b == 0xf0 {
                        self.sysex.clear();
                        self.sysex.push(0xf0);
                        self.in_sysex = true;
                    } else if !self.in_sysex {
                        // continuation of a SysEx whose start we missed
                        if !matches!(end, 0xf7 | 0xf0 | 0xf4) {
                            return;
                        }
                        i = j + 1;
                        running = None;
                        continue;
                    }
                    self.sysex.extend_from_slice(&data);
                    match end {
                        0xf7 => {
                            self.sysex.push(0xf7);
                            if self.sysex.len() <= MAX_SYSEX {
                                out(&self.sysex);
                            }
                            self.sysex.clear();
                            self.in_sysex = false;
                        }
                        0xf0 => {
                            // more segments follow in later packets
                            if self.sysex.len() > MAX_SYSEX {
                                self.sysex.clear();
                                self.in_sysex = false;
                            }
                        }
                        0xf4 => {
                            self.sysex.clear();
                            self.in_sysex = false;
                        }
                        _ => {
                            self.sysex.clear();
                            self.in_sysex = false;
                            return;
                        }
                    }
                    running = None;
                    i = j + 1;
                }
                0xf8..=0xff => {
                    out(&[b]);
                    i += 1;
                }
                0xf1..=0xf6 => {
                    let n = message_len(b);
                    let Some(m) = l.get(i..i + n).filter(|m| m[1..].iter().all(|&c| c < 0x80)) else { return };
                    if !matches!(b, 0xf4 | 0xf5) {
                        out(m);
                    }
                    running = None;
                    i += n;
                }
                0x80..=0xef => {
                    let n = message_len(b);
                    let Some(m) = l.get(i..i + n).filter(|m| m[1..].iter().all(|&c| c < 0x80)) else { return };
                    out(m);
                    running = Some(b);
                    i += n;
                }
                _ => {
                    let Some(st) = running else { return };
                    let n = message_len(st) - 1;
                    let Some(d) = l.get(i..i + n).filter(|d| d.iter().all(|&c| c < 0x80)) else { return };
                    let mut m = [st, 0, 0];
                    m[1..1 + n].copy_from_slice(d);
                    out(&m[..1 + n]);
                    i += n;
                }
            }
        }
    }
}

const NOTE_NAMES: [&str; 12] = ["C", "C#", "D", "D#", "E", "F", "F#", "G", "G#", "A", "A#", "B"];

/// Short human-readable description of a MIDI message, for the activity list.
pub fn describe(m: &[u8]) -> String {
    let Some(&st) = m.first() else { return String::new() };
    let d1 = m.get(1).copied().unwrap_or(0);
    let d2 = m.get(2).copied().unwrap_or(0);
    let ch = (st & 0x0f) + 1;
    let note = |n: u8| format!("{}{}", NOTE_NAMES[(n % 12) as usize], n as i32 / 12 - 1);
    match st & 0xf0 {
        0x80 => format!("ch {ch} note off {}", note(d1)),
        0x90 if d2 == 0 => format!("ch {ch} note off {}", note(d1)),
        0x90 => format!("ch {ch} note on {} vel {d2}", note(d1)),
        0xa0 => format!("ch {ch} aftertouch {} {d2}", note(d1)),
        0xb0 => format!("ch {ch} CC {d1} = {d2}"),
        0xc0 => format!("ch {ch} program {}", d1 as u16 + 1),
        0xd0 => format!("ch {ch} pressure {d1}"),
        0xe0 => format!("ch {ch} pitch bend {:+}", ((d2 as i32) << 7 | d1 as i32) - 8192),
        _ => match st {
            0xf0 => format!("SysEx {} bytes", m.len()),
            0xf1 => format!("MTC quarter frame {d1:02x}"),
            0xf2 => format!("song position {}", (d2 as u16) << 7 | d1 as u16),
            0xf3 => format!("song select {d1}"),
            0xf6 => "tune request".into(),
            0xf8 => "clock".into(),
            0xfa => "start".into(),
            0xfb => "continue".into(),
            0xfc => "stop".into(),
            0xfe => "active sensing".into(),
            0xff => "system reset".into(),
            _ => format!("{st:02x}"),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode_all(d: &mut Decoder, packet: &[u8]) -> Vec<Vec<u8>> {
        let (_, s) = parse_packet(packet).expect("RTP-MIDI packet");
        let mut v = vec![];
        d.decode(&s, &mut |m| v.push(m.to_vec()));
        v
    }

    #[test]
    fn session_packets_roundtrip_and_layout() {
        let inv = SessionPacket::Invitation { token: 0x01020304, ssrc: 0xa1b2c3d4, name: "Inferno-VSC".into() };
        let b = inv.encode();
        assert_eq!(&b[..16], &[0xff, 0xff, b'I', b'N', 0, 0, 0, 2, 1, 2, 3, 4, 0xa1, 0xb2, 0xc3, 0xd4]);
        assert_eq!(&b[16..], b"Inferno-VSC\0");
        assert_eq!(SessionPacket::parse(&b), Some(inv));

        let ck = SessionPacket::Sync { ssrc: 7, count: 1, timestamps: [1, 0x1122334455667788, 0] };
        let b = ck.encode();
        assert_eq!(b.len(), 36);
        assert_eq!(&b[..12], &[0xff, 0xff, b'C', b'K', 0, 0, 0, 7, 1, 0, 0, 0]);
        assert_eq!(SessionPacket::parse(&b), Some(ck));

        for p in [
            SessionPacket::Accept { token: 9, ssrc: 10, name: String::new() },
            SessionPacket::Reject { token: 9, ssrc: 10 },
            SessionPacket::End { token: 9, ssrc: 10 },
            SessionPacket::Feedback { ssrc: 10, seq: 0xbeef },
        ] {
            assert_eq!(SessionPacket::parse(&p.encode()), Some(p));
        }
        assert_eq!(SessionPacket::Feedback { ssrc: 1, seq: 2 }.encode().len(), 12);
        assert_eq!(SessionPacket::parse(b"\xff\xffIN\0\0"), None, "truncated");
        assert_eq!(SessionPacket::parse(b"\xff\xffXX\0\0\0\0\0\0\0\0\0\0\0\0"), None);
    }

    #[test]
    fn accepts_invitation_without_trailing_nul() {
        // Some senders leave out the NUL after the name.
        let p = [
            0xff, 0xff, 0x49, 0x4e, 0, 0, 0, 2, 0xf8, 0xd1, 0x8a, 0x12, 0x3a, 0x2f, 0x70, 0x0e, b'M', b'a', b'c', b'B', b'o',
            b'o', b'k',
        ];
        assert_eq!(
            SessionPacket::parse(&p),
            Some(SessionPacket::Invitation { token: 0xf8d18a12, ssrc: 0x3a2f700e, name: "MacBook".into() })
        );
    }

    #[test]
    fn packet_roundtrip() {
        let msgs: Vec<&[u8]> = vec![&[0x90, 60, 100], &[0xf8], &[0xc3, 5], &[0xe0, 0, 0x40], &[0xf0, 0x7e, 0x7f, 0x06, 0x01, 0xf7]];
        let lists = midi_lists(msgs.iter().copied(), MAX_LIST);
        assert_eq!(lists.len(), 1);
        assert_eq!(lists[0], [0x90, 60, 100, 0, 0xf8, 0, 0xc3, 5, 0, 0xe0, 0, 0x40, 0, 0xf0, 0x7e, 0x7f, 0x06, 0x01, 0xf7]);
        let h = RtpHeader { seq: 513, timestamp: 0xdeadbeef, ssrc: 42 };
        let p = encode_packet(&h, &lists[0]);
        assert_eq!(&p[..2], &[0x80, 0x61]);
        assert_eq!(&p[12..14], &[0x80, 19], "long header (B = 1) for a list over 15 bytes");
        let (h2, s) = parse_packet(&p).unwrap();
        assert_eq!(h2, h);
        assert!(!s.first_delta && !s.journal);
        let got = decode_all(&mut Decoder::default(), &p);
        assert_eq!(got, msgs.iter().map(|m| m.to_vec()).collect::<Vec<_>>());

        // a short list uses the one-byte header
        let p = encode_packet(&h, &[0x80, 60, 0]);
        assert_eq!(p[12], 3);
        assert_eq!(decode_all(&mut Decoder::default(), &p), vec![vec![0x80, 60, 0]]);
    }

    #[test]
    fn decodes_running_status_deltas_and_journal() {
        // Z = 1 (delta before the first command), J = 1 (journal follows, ignored),
        // running status on the second note, a two-byte delta time before the third.
        let list = [0x00, 0x90, 60, 100, 0x05, 64, 90, 0x81, 0x00, 67, 80, 0x00, 0xb1, 7, 127];
        let mut p = vec![0x80, 0xe1, 0, 1, 0, 0, 0, 0, 0, 0, 0, 9];
        p.push(0x80 | 0x40 | 0x20);
        p.push(list.len() as u8);
        p.extend_from_slice(&list);
        p.extend_from_slice(&[0x80, 0x00, 0x01, 0x02]); // journal bytes
        let got = decode_all(&mut Decoder::default(), &p);
        assert_eq!(got, vec![vec![0x90, 60, 100], vec![0x90, 64, 90], vec![0x90, 67, 80], vec![0xb1, 7, 127]]);
    }

    #[test]
    fn real_time_keeps_running_status_and_system_common_ends_it() {
        let list = [0x90, 60, 100, 0, 0xf8, 0, 61, 100, 0, 0xf3, 2, 0, 62, 100];
        let mut d = Decoder::default();
        let p = encode_packet(&RtpHeader { seq: 0, timestamp: 0, ssrc: 0 }, &list);
        let got = decode_all(&mut d, &p);
        assert_eq!(got, vec![vec![0x90, 60, 100], vec![0xf8], vec![0x90, 61, 100], vec![0xf3, 2]], "data byte after F3 has no status");
    }

    #[test]
    fn long_sysex_is_segmented_and_joined() {
        let mut sx = vec![0xf0];
        sx.extend((0..2500).map(|i| (i % 128) as u8));
        sx.push(0xf7);
        let lists = midi_lists([&[0x90u8, 1, 2][..], &sx, &[0x80, 1, 0]], MAX_LIST);
        assert_eq!(lists.len(), 5, "note, three SysEx segments, note");
        assert_eq!(lists[1][0], 0xf0);
        assert_eq!(*lists[1].last().unwrap(), 0xf0);
        assert_eq!(lists[2][0], 0xf7);
        assert_eq!(*lists[2].last().unwrap(), 0xf0);
        assert_eq!(*lists[3].last().unwrap(), 0xf7);
        assert!(lists.iter().all(|l| l.len() <= MAX_LIST));
        let mut d = Decoder::default();
        let mut got = vec![];
        for (i, l) in lists.iter().enumerate() {
            got.extend(decode_all(&mut d, &encode_packet(&RtpHeader { seq: i as u16, timestamp: 0, ssrc: 1 }, l)));
        }
        assert_eq!(got, vec![vec![0x90, 1, 2], sx, vec![0x80, 1, 0]]);
    }

    #[test]
    fn cancelled_and_orphaned_sysex_segments_are_dropped() {
        let mut d = Decoder::default();
        let h = RtpHeader { seq: 0, timestamp: 0, ssrc: 1 };
        assert!(decode_all(&mut d, &encode_packet(&h, &[0xf0, 1, 2, 0xf0])).is_empty());
        assert!(decode_all(&mut d, &encode_packet(&h, &[0xf7, 3, 0xf4])).is_empty(), "cancelled");
        assert!(decode_all(&mut d, &encode_packet(&h, &[0xf7, 4, 0xf7])).is_empty(), "start was cancelled");
        // a real-time byte inside a SysEx comes out on its own
        assert_eq!(decode_all(&mut d, &encode_packet(&h, &[0xf0, 1, 0xf8, 2, 0xf7])), vec![vec![0xf8], vec![0xf0, 1, 2, 0xf7]]);
    }

    #[test]
    fn invalid_messages_are_not_sent() {
        let lists = midi_lists([&[0x90u8, 200, 1][..], &[0x90, 1], &[0x40], &[], &[0xf0, 1, 2], &[0xf8]], MAX_LIST);
        assert_eq!(lists, vec![vec![0xf8]]);
    }

    #[test]
    fn rejects_non_midi_and_truncated_packets() {
        assert!(parse_packet(&[0x80, 0x60, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]).is_none(), "other payload type");
        assert!(parse_packet(&[0x80, 0x61, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 5, 0x90]).is_none(), "list longer than packet");
        assert!(parse_packet(&SessionPacket::End { token: 1, ssrc: 2 }.encode()).is_none());
        // truncated note: decoding stops quietly
        let p = encode_packet(&RtpHeader { seq: 0, timestamp: 0, ssrc: 0 }, &[0xf8, 0, 0x90, 60]);
        assert_eq!(decode_all(&mut Decoder::default(), &p), vec![vec![0xf8]]);
    }

    #[test]
    fn descriptions() {
        assert_eq!(describe(&[0x90, 60, 100]), "ch 1 note on C4 vel 100");
        assert_eq!(describe(&[0x9f, 61, 0]), "ch 16 note off C#4");
        assert_eq!(describe(&[0xe0, 0, 0x40]), "ch 1 pitch bend +0");
        assert_eq!(describe(&[0xc0, 0]), "ch 1 program 1");
        assert_eq!(describe(&[0xf0, 1, 0xf7]), "SysEx 3 bytes");
    }
}
