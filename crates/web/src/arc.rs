//! Client side of the Dante ARC control protocol (UDP, normally port 4440).
//!
//! Packet: protocol u16 (0x27ff), total length u16, sequence u16, opcode u16, result u16 (0 in
//! requests), then content. String pointers inside replies are offsets from the packet start.
//! Formats follow what Dante Controller and network-audio-controller (netaudio, public domain)
//! send, and what Inferno's device server answers, so both real Dante gear and Inferno devices
//! (dante-x32, inferno-vsc) work.

use anyhow::{anyhow, bail, Result};
use std::io::ErrorKind;
use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicU16, Ordering};
use std::time::{Duration, Instant};

pub const PROTOCOL: u16 = 0x27ff;
pub const DEFAULT_PORT: u16 = 4440;
const HEADER: usize = 10;
const RESULT_OK: u16 = 0x0001;
const RESULT_MORE_PAGES: u16 = 0x8112;

const OP_CHANNEL_COUNT: u16 = 0x1000;
const OP_DEVICE_NAME: u16 = 0x1002;
const OP_TX_CHANNELS: u16 = 0x2000;
const OP_TX_CHANNEL_NAMES: u16 = 0x2010;
const OP_TX_CHANNEL_RENAME: u16 = 0x2013;
const OP_RX_CHANNELS: u16 = 0x3000;
const OP_RX_CHANNEL_RENAME: u16 = 0x3001;
const OP_SUBSCRIBE: u16 = 0x3010;
const OP_UNSUBSCRIBE: u16 = 0x3014;

/// Older Dante firmware accepts at most 16 subscriptions per request.
pub const SUBSCRIBE_BATCH: usize = 16;

const TIMEOUT: Duration = Duration::from_millis(400);
const ATTEMPTS: usize = 3;

static SEQ: AtomicU16 = AtomicU16::new(1);

struct Reply {
  code: u16,
  packet: Vec<u8>,
}

impl Reply {
  fn content(&self) -> &[u8] {
    &self.packet[HEADER..]
  }
  fn ok(&self) -> bool {
    self.code == RESULT_OK || self.code == RESULT_MORE_PAGES
  }
  fn str_at(&self, pointer: u16) -> Option<String> {
    let start = pointer as usize;
    if start == 0 || start >= self.packet.len() {
      return None;
    }
    let end = self.packet[start..].iter().position(|&b| b == 0).map(|p| start + p)?;
    Some(String::from_utf8_lossy(&self.packet[start..end]).into_owned())
  }
}

fn u16_at(data: &[u8], offset: usize) -> Option<u16> {
  data.get(offset..offset + 2).map(|s| u16::from_be_bytes([s[0], s[1]]))
}

fn u32_at(data: &[u8], offset: usize) -> Option<u32> {
  data.get(offset..offset + 4).map(|s| u32::from_be_bytes([s[0], s[1], s[2], s[3]]))
}

fn packet(seq: u16, opcode: u16, content: &[u8]) -> Vec<u8> {
  let len = (HEADER + content.len()) as u16;
  let mut p = Vec::with_capacity(len as usize);
  for word in [PROTOCOL, len, seq, opcode, 0] {
    p.extend_from_slice(&word.to_be_bytes());
  }
  p.extend_from_slice(content);
  p
}

fn request(addr: SocketAddr, opcode: u16, content: &[u8]) -> Result<Reply> {
  let sock = UdpSocket::bind(("0.0.0.0", 0))?;
  sock.set_read_timeout(Some(TIMEOUT))?;
  let seq = SEQ.fetch_add(1, Ordering::Relaxed);
  let pkt = packet(seq, opcode, content);
  let mut buf = [0u8; 2048];
  for _ in 0..ATTEMPTS {
    sock.send_to(&pkt, addr)?;
    let deadline = Instant::now() + TIMEOUT;
    while Instant::now() < deadline {
      match sock.recv_from(&mut buf) {
        Ok((n, from)) => {
          if n >= HEADER && from.ip() == addr.ip() && u16_at(&buf, 4) == Some(seq) {
            return Ok(Reply { code: u16_at(&buf, 8).unwrap_or(0), packet: buf[..n].to_vec() });
          }
        }
        Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => break,
        // Windows reports an earlier ICMP "port unreachable" this way; retry like a timeout.
        Err(e) if e.kind() == ErrorKind::ConnectionReset => {
          std::thread::sleep(Duration::from_millis(50));
          break;
        }
        Err(e) => return Err(e.into()),
      }
    }
  }
  bail!("no reply from {addr} to request {opcode:#06x}")
}

fn request_ok(addr: SocketAddr, opcode: u16, content: &[u8]) -> Result<Reply> {
  let r = request(addr, opcode, content)?;
  if !r.ok() {
    bail!("device {addr} rejected request {opcode:#06x} (result {:#06x})", r.code);
  }
  Ok(r)
}

/// Fetches every page of a channel list. `parse` returns the highest channel id on the page.
fn paged(
  addr: SocketAddr,
  opcode: u16,
  last_channel: u16,
  mut parse: impl FnMut(&Reply) -> Option<u16>,
) -> Result<()> {
  let mut start: u16 = 1;
  for _ in 0..64 {
    let mut content = [0u8; 6];
    content[1] = 1;
    content[2..4].copy_from_slice(&start.to_be_bytes());
    content[4..6].copy_from_slice(&last_channel.to_be_bytes());
    let r = request_ok(addr, opcode, &content)?;
    let last = parse(&r);
    match last {
      Some(id) if r.code == RESULT_MORE_PAGES && id >= start => start = id + 1,
      _ => return Ok(()),
    }
  }
  Ok(())
}

pub fn device_name(addr: SocketAddr) -> Result<String> {
  let r = request_ok(addr, OP_DEVICE_NAME, &[])?;
  r.str_at(HEADER as u16).filter(|s| !s.is_empty()).ok_or_else(|| anyhow!("empty device name"))
}

#[derive(Debug, Clone, Copy)]
pub struct Counts {
  pub tx: u16,
}

pub fn channel_counts(addr: SocketAddr) -> Result<Counts> {
  let r = request_ok(addr, OP_CHANNEL_COUNT, &[])?;
  let c = r.content();
  Ok(Counts { tx: u16_at(c, 2).ok_or_else(|| anyhow!("short reply"))? })
}

#[derive(Debug, Clone)]
pub struct TxChannel {
  pub id: u16,
  pub factory_name: String,
  pub name: String,
}

pub fn tx_channels(addr: SocketAddr, count: u16) -> Result<(Vec<TxChannel>, Option<u32>)> {
  let mut channels: Vec<TxChannel> = Vec::new();
  let mut sample_rate = None;
  if count == 0 {
    return Ok((channels, None));
  }
  paged(addr, OP_TX_CHANNELS, 0, |r| {
    let c = r.content();
    let n = *c.get(1)? as usize;
    let mut last = None;
    for i in 0..n {
      let rec = HEADER + 2 + i * 8;
      let id = u16_at(&r.packet, rec)?;
      let common = u16_at(&r.packet, rec + 4)?;
      let name = r.str_at(u16_at(&r.packet, rec + 6)?).unwrap_or_default();
      if sample_rate.is_none() && common != 0 {
        sample_rate = u32_at(&r.packet, common as usize);
      }
      channels.push(TxChannel { id, name: name.clone(), factory_name: name });
      last = Some(id);
    }
    last
  })?;
  // Friendly names (what Dante Controller shows after a rename). Not every device answers.
  let _ = paged(addr, OP_TX_CHANNEL_NAMES, count, |r| {
    let c = r.content();
    let n = *c.get(1)? as usize;
    let mut last = None;
    for i in 0..n {
      let rec = HEADER + 2 + i * 6;
      let id = u16_at(&r.packet, rec + 2)?;
      if let Some(name) = r.str_at(u16_at(&r.packet, rec + 4)?).filter(|s| !s.is_empty()) {
        if let Some(ch) = channels.iter_mut().find(|ch| ch.id == id) {
          ch.name = name;
        }
      }
      last = Some(id);
    }
    last
  });
  Ok((channels, sample_rate))
}

#[derive(Debug, Clone, PartialEq)]
pub struct RxChannel {
  pub id: u16,
  pub name: String,
  pub tx_channel: Option<String>,
  pub tx_device: Option<String>,
  pub status: u32,
}

pub fn rx_channels(addr: SocketAddr) -> Result<Vec<RxChannel>> {
  let mut channels = Vec::new();
  paged(addr, OP_RX_CHANNELS, 0, |r| {
    let c = r.content();
    let n = *c.get(1)? as usize;
    let mut last = None;
    for i in 0..n {
      let rec = HEADER + 2 + i * 20;
      let id = u16_at(&r.packet, rec)?;
      let tx_channel = r.str_at(u16_at(&r.packet, rec + 6)?).filter(|s| !s.is_empty());
      let tx_device = r.str_at(u16_at(&r.packet, rec + 8)?).filter(|s| !s.is_empty());
      let name = r.str_at(u16_at(&r.packet, rec + 10)?).unwrap_or_default();
      let status = u32_at(&r.packet, rec + 12)?;
      channels.push(RxChannel { id, name, tx_channel, tx_device, status });
      last = Some(id);
    }
    last
  })?;
  Ok(channels)
}

/// What a receive channel's subscription status word means, as shown in the UI.
pub fn status_state(status: u32, subscribed: bool) -> &'static str {
  if !subscribed {
    return "none";
  }
  match status & 0xff {
    9 | 10 => "ok",
    0 | 1 | 3 | 8 => "pending",
    _ => "error",
  }
}

pub struct Subscription<'a> {
  pub rx_channel: u16,
  pub tx_channel: &'a str,
  pub tx_device: &'a str,
}

/// Subscribes receive channels of the device at `addr`. At most [`SUBSCRIBE_BATCH`] per call.
pub fn subscribe(addr: SocketAddr, subs: &[Subscription]) -> Result<()> {
  if subs.is_empty() || subs.len() > SUBSCRIBE_BATCH {
    bail!("between 1 and {SUBSCRIBE_BATCH} subscriptions per request");
  }
  request_ok(addr, OP_SUBSCRIBE, &subscribe_content(subs))?;
  Ok(())
}

fn subscribe_content(subs: &[Subscription]) -> Vec<u8> {
  // Records, then a string table that starts at least 52 bytes into the packet like DC's.
  let strings_start = (HEADER + 2 + 6 * subs.len()).max(52);
  let mut records = Vec::new();
  let mut strings = Vec::new();
  for s in subs {
    let ch = (strings_start + strings.len()) as u16;
    strings.extend_from_slice(s.tx_channel.as_bytes());
    strings.push(0);
    let dev = (strings_start + strings.len()) as u16;
    strings.extend_from_slice(s.tx_device.as_bytes());
    strings.push(0);
    for word in [s.rx_channel, ch, dev] {
      records.extend_from_slice(&word.to_be_bytes());
    }
  }
  let mut content = vec![0x02, subs.len() as u8];
  content.extend_from_slice(&records);
  content.resize(strings_start - HEADER, 0);
  content.extend_from_slice(&strings);
  content
}

pub fn unsubscribe(addr: SocketAddr, rx_channel: u16) -> Result<()> {
  // A u32 count (its high half is the header's result word) and u32 channel numbers. Inferno
  // only reads the first channel, so send one per request.
  let mut content = Vec::new();
  content.extend_from_slice(&1u16.to_be_bytes());
  content.extend_from_slice(&(rx_channel as u32).to_be_bytes());
  request_ok(addr, OP_UNSUBSCRIBE, &content)?;
  Ok(())
}

pub fn rename_rx(addr: SocketAddr, channel: u16, name: &str) -> Result<()> {
  let mut content = vec![0x02, 0x01];
  content.extend_from_slice(&channel.to_be_bytes());
  content.extend_from_slice(&((HEADER + 10) as u16).to_be_bytes());
  content.extend_from_slice(&[0; 4]);
  content.extend_from_slice(name.as_bytes());
  content.push(0);
  request_ok(addr, OP_RX_CHANNEL_RENAME, &content)?;
  Ok(())
}

pub fn rename_tx(addr: SocketAddr, channel: u16, name: &str) -> Result<()> {
  let mut content = vec![0x02, 0x01, 0, 0];
  content.extend_from_slice(&channel.to_be_bytes());
  content.extend_from_slice(&((HEADER + 14) as u16).to_be_bytes());
  content.extend_from_slice(&[0; 6]);
  content.extend_from_slice(name.as_bytes());
  content.push(0);
  request_ok(addr, OP_TX_CHANNEL_RENAME, &content)?;
  Ok(())
}

/// Dante names: 1-31 characters, no '=', '.' or '@' (they separate fields in mDNS names).
pub fn valid_name(name: &str) -> bool {
  !name.is_empty() && name.len() <= 31 && !name.chars().any(|c| matches!(c, '=' | '.' | '@') || c.is_control())
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn subscribe_layout_matches_dante_controller() {
    // Same bytes netaudio's build_add_subscriptions makes for one route.
    let subs = [Subscription { rx_channel: 3, tx_channel: "01", tx_device: "DVS" }];
    let p = packet(7, OP_SUBSCRIBE, &subscribe_content(&subs));
    assert_eq!(&p[..10], &[0x27, 0xff, 0, 59, 0, 7, 0x30, 0x10, 0, 0]);
    assert_eq!(&p[10..18], &[0x02, 1, 0, 3, 0, 52, 0, 55]);
    assert!(p[18..52].iter().all(|&b| b == 0));
    assert_eq!(&p[52..], b"01\0DVS\0");
  }

  #[test]
  fn subscribe_string_table_moves_past_long_record_lists() {
    let subs: Vec<_> =
      (1..=16).map(|i| Subscription { rx_channel: i, tx_channel: "1", tx_device: "A" }).collect();
    let p = packet(1, OP_SUBSCRIBE, &subscribe_content(&subs));
    let first_pointer = u16_at(&p, 14).unwrap() as usize;
    assert_eq!(first_pointer, HEADER + 2 + 6 * 16);
    assert_eq!(&p[first_pointer..first_pointer + 2], b"1\0");
  }

  #[test]
  fn parses_rx_page() {
    // One record: channel 1 "In 1" subscribed to "01"@"DVS", status receiving unicast.
    let mut p = packet(1, OP_RX_CHANNELS, &[]);
    p[8..10].copy_from_slice(&RESULT_OK.to_be_bytes());
    p.extend_from_slice(&[0, 1]);
    let strings = (HEADER + 2 + 20) as u16;
    for w in [1u16, 6, 0, strings, strings + 3, strings + 7] {
      p.extend_from_slice(&w.to_be_bytes());
    }
    p.extend_from_slice(&0x0101_0009u32.to_be_bytes());
    p.extend_from_slice(&0u32.to_be_bytes());
    p.extend_from_slice(b"01\0DVS\0In 1\0");
    let r = Reply { code: RESULT_OK, packet: p };
    assert_eq!(r.str_at(strings), Some("01".into()));
    assert_eq!(r.str_at(strings + 3), Some("DVS".into()));
    assert_eq!(r.str_at(strings + 7), Some("In 1".into()));
    assert_eq!(status_state(0x0101_0009, true), "ok");
    assert_eq!(status_state(1, true), "pending");
    assert_eq!(status_state(0, false), "none");
  }

  #[test]
  fn unsubscribe_layout() {
    let mut content = Vec::new();
    content.extend_from_slice(&1u16.to_be_bytes());
    content.extend_from_slice(&5u32.to_be_bytes());
    let p = packet(1, OP_UNSUBSCRIBE, &content);
    // netaudio: count u32 at 8, channel u32 at 12.
    assert_eq!(u32_at(&p, 8), Some(1));
    assert_eq!(u32_at(&p, 12), Some(5));
  }

  #[test]
  fn names() {
    assert!(valid_name("Kick In"));
    assert!(!valid_name(""));
    assert!(!valid_name("a.b"));
    assert!(!valid_name("a@b"));
    assert!(!valid_name(&"x".repeat(32)));
  }
}
