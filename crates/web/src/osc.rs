//! OSC control for Home Assistant and Companion (UDP, default port 9000).
//!
//! | Address | Arguments | Action |
//! |---|---|---|
//! | `/dc/preset/recall` | name or 1-based number | Recall a routing preset |
//! | `/dc/preset/save` | name | Save the current routing as a preset |
//! | `/dc/mixpreset/recall` | name or 1-based number | Recall a mix preset |
//! | `/dc/mixpreset/save` | name | Save the mixer levels as a mix preset |
//! | `/dc/route` | rx device, rx channel, tx device, tx channel | Make one route |
//! | `/dc/unroute` | rx device, rx channel | Clear one route |
//! | `/dc/clock/mode` | `auto` or `manual` | Clock mode |
//! | `/dc/clock/source` | `console`, `pi` or `dante` | Pick a clock source (sets mode manual) |
//! | `/dc/mixer/{1-8}/gain`, `/dc/mixer/master/gain` | dB | Mixer level |
//! | `/dc/mixer/{1-8}/mute`, `/dc/mixer/master/mute` | 0/1 | Mixer mute |
//! | `/dc/mixer/out{1-4}/gain`, `/dc/mixer/out{1-4}/mute` | dB, 0/1 | Mixer output level, mute |
//! | `/dc/mixer/out{1-4}/eq/{1-24}` | dB (-12 to 12) | Mixer output EQ band |
//! | `/dc/mixer/out{1-4}/eq/on` | 0/1 | Mixer output EQ on/off |
//! | `/dc/mixer/out{1-4}/eq/flat` | none | All EQ bands of an output to 0 dB |
//! | `/dc/mixer/enabled` | 0/1 | Mixer device on/off |
//! | `/dc/spotify` | 0/1 | Spotify on/off |
//! | `/dc/status` | none | Send all feedback now |
//!
//! Channels are names or 1-based numbers. Every sender is remembered for 10 minutes and gets
//! feedback when a value changes (`/dc/preset/current`, `/dc/clock/active`, `/dc/console`,
//! the mixer levels, ...), plus `/dc/error` with the reason when a command fails.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Result};
use dc_proto::agent::Request;
use log::{info, warn};
use serde_json::{json, Value};

use crate::agent_client;
use crate::hub::Hub;

const CLIENT_TTL: Duration = Duration::from_secs(600);
const FEEDBACK_EVERY: Duration = Duration::from_millis(500);

#[derive(Clone, Debug, PartialEq)]
pub enum Arg {
    Int(i64),
    Float(f64),
    Str(String),
    Bool(bool),
}

impl Arg {
    fn as_str(&self) -> String {
        match self {
            Arg::Int(i) => i.to_string(),
            Arg::Float(f) => f.to_string(),
            Arg::Str(s) => s.clone(),
            Arg::Bool(b) => (*b as u8).to_string(),
        }
    }

    fn as_f64(&self) -> Option<f64> {
        match self {
            Arg::Int(i) => Some(*i as f64),
            Arg::Float(f) => Some(*f),
            Arg::Str(s) => s.trim().parse().ok(),
            Arg::Bool(b) => Some(*b as u8 as f64),
        }
    }

    fn as_bool(&self) -> Option<bool> {
        match self {
            Arg::Str(s) => match s.trim().to_ascii_lowercase().as_str() {
                "1" | "on" | "true" | "yes" => Some(true),
                "0" | "off" | "false" | "no" => Some(false),
                _ => None,
            },
            other => other.as_f64().map(|v| v >= 0.5),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Message {
    pub addr: String,
    pub args: Vec<Arg>,
}

fn pad4(n: usize) -> usize {
    (n + 4) & !3
}

fn read_str(b: &[u8], pos: &mut usize) -> Option<String> {
    let rest = b.get(*pos..)?;
    let end = rest.iter().position(|&c| c == 0)?;
    let s = std::str::from_utf8(&rest[..end]).ok()?.to_owned();
    *pos += pad4(end);
    Some(s)
}

fn read_4(b: &[u8], pos: &mut usize) -> Option<[u8; 4]> {
    let v = b.get(*pos..*pos + 4)?.try_into().ok()?;
    *pos += 4;
    Some(v)
}

fn read_8(b: &[u8], pos: &mut usize) -> Option<[u8; 8]> {
    let v = b.get(*pos..*pos + 8)?.try_into().ok()?;
    *pos += 8;
    Some(v)
}

/// Parses a packet: one message, or a bundle (nested bundles too) of them.
pub fn parse(b: &[u8], out: &mut Vec<Message>) -> Option<()> {
    if b.starts_with(b"#bundle\0") {
        let mut pos = 16;
        while pos + 4 <= b.len() {
            let len = u32::from_be_bytes(b[pos..pos + 4].try_into().ok()?) as usize;
            pos += 4;
            parse(b.get(pos..pos + len)?, out)?;
            pos += len;
        }
        return Some(());
    }
    let mut pos = 0;
    let addr = read_str(b, &mut pos)?;
    if !addr.starts_with('/') {
        return None;
    }
    let tags = if pos < b.len() { read_str(b, &mut pos)? } else { ",".into() };
    let mut args = Vec::new();
    for t in tags.strip_prefix(',')?.chars() {
        args.push(match t {
            'i' => Arg::Int(i32::from_be_bytes(read_4(b, &mut pos)?) as i64),
            'h' => Arg::Int(i64::from_be_bytes(read_8(b, &mut pos)?)),
            'f' => Arg::Float(f32::from_be_bytes(read_4(b, &mut pos)?) as f64),
            'd' => Arg::Float(f64::from_be_bytes(read_8(b, &mut pos)?)),
            's' | 'S' => Arg::Str(read_str(b, &mut pos)?),
            'T' => Arg::Bool(true),
            'F' => Arg::Bool(false),
            'N' | 'I' => continue,
            _ => return None,
        });
    }
    out.push(Message { addr, args });
    Some(())
}

fn push_str(v: &mut Vec<u8>, s: &str) {
    v.extend_from_slice(s.as_bytes());
    let n = pad4(s.len()) - s.len();
    v.extend(std::iter::repeat(0).take(n));
}

pub fn encode(addr: &str, args: &[Arg]) -> Vec<u8> {
    let mut v = Vec::new();
    push_str(&mut v, addr);
    let mut tags = String::from(",");
    for a in args {
        tags.push(match a {
            Arg::Int(_) => 'i',
            Arg::Float(_) => 'f',
            Arg::Str(_) => 's',
            Arg::Bool(true) => 'T',
            Arg::Bool(false) => 'F',
        });
    }
    push_str(&mut v, &tags);
    for a in args {
        match a {
            Arg::Int(i) => v.extend_from_slice(&(*i as i32).to_be_bytes()),
            Arg::Float(f) => v.extend_from_slice(&(*f as f32).to_be_bytes()),
            Arg::Str(s) => push_str(&mut v, s),
            Arg::Bool(_) => {}
        }
    }
    v
}

pub struct Osc {
    socket: UdpSocket,
    hub: Arc<Hub>,
    allow: Vec<IpAddr>,
    clients: Mutex<HashMap<SocketAddr, Instant>>,
    /// What each client was last sent.
    sent: Mutex<HashMap<String, Arg>>,
}

impl Osc {
    pub fn start(listen: SocketAddr, hub: Arc<Hub>, allow: Vec<IpAddr>) -> Result<Arc<Self>> {
        let socket = UdpSocket::bind(listen).map_err(|e| anyhow!("OSC on {listen}: {e}"))?;
        let osc = Arc::new(Self { socket, hub, allow, clients: Mutex::default(), sent: Mutex::default() });
        let o = osc.clone();
        std::thread::Builder::new().name("osc".into()).spawn(move || o.receive())?;
        let o = osc.clone();
        std::thread::Builder::new().name("osc-feedback".into()).spawn(move || o.feedback_loop())?;
        info!("OSC on udp {listen}{}", if osc.allow.is_empty() { String::new() } else { format!(" (only from {:?})", osc.allow) });
        Ok(osc)
    }

    fn receive(&self) {
        let mut buf = vec![0u8; 65536];
        loop {
            let (n, from) = match self.socket.recv_from(&mut buf) {
                Ok(x) => x,
                Err(_) => continue,
            };
            if !self.allow.is_empty() && !self.allow.contains(&from.ip()) {
                continue;
            }
            let mut msgs = Vec::new();
            if parse(&buf[..n], &mut msgs).is_none() {
                continue;
            }
            self.clients.lock().unwrap().insert(from, Instant::now());
            for m in msgs {
                match self.command(&m) {
                    Ok(Some(all)) if all => self.send_all_feedback(from),
                    Ok(_) => {}
                    Err(e) => {
                        warn!("OSC {} from {from}: {e:#}", m.addr);
                        self.send(from, "/dc/error", &[Arg::Str(format!("{}: {e:#}", m.addr))]);
                    }
                }
            }
            // Changes show up in the next feedback round; make it come now.
            self.sent.lock().unwrap().clear();
        }
    }

    fn send(&self, to: SocketAddr, addr: &str, args: &[Arg]) {
        let _ = self.socket.send_to(&encode(addr, args), to);
    }

    /// Runs one command. `Ok(Some(true))` asks for all feedback to go to the sender.
    fn command(&self, m: &Message) -> Result<Option<bool>> {
        let a = &m.args;
        let s = |i: usize| a.get(i).map(Arg::as_str).ok_or_else(|| anyhow!("argument {} missing", i + 1));
        let f = |i: usize| a.get(i).and_then(Arg::as_f64).ok_or_else(|| anyhow!("argument {} must be a number", i + 1));
        let b = |i: usize| a.get(i).and_then(Arg::as_bool).ok_or_else(|| anyhow!("argument {} must be 0 or 1", i + 1));
        let parts: Vec<&str> = m.addr.trim_end_matches('/').split('/').skip(1).collect();
        if parts.first() != Some(&"dc") {
            bail!("unknown address (use /dc/...)");
        }
        let errors = |list: Vec<String>| if list.is_empty() { Ok(None) } else { Err(anyhow!(list.join("; "))) };
        match &parts[1..] {
            ["status"] => return Ok(Some(true)),
            ["preset", "recall"] => {
                let name = self.hub.preset_name(&s(0)?)?;
                info!("OSC: recalling preset \"{name}\"");
                return errors(self.hub.apply_preset(&name)?);
            }
            ["preset", "save"] => {
                self.hub.save_preset(&s(0)?, &[])?;
            }
            ["mixpreset", "recall"] => {
                agent(Request::MixPresetRecall { name: s(0)? })?;
            }
            ["mixpreset", "save"] => {
                agent(Request::MixPresetSave { name: s(0)? })?;
            }
            ["route"] => return errors(self.hub.route_named(&s(0)?, &s(1)?, &s(2)?, &s(3)?)?),
            ["unroute"] => return errors(self.hub.unroute_named(&s(0)?, &s(1)?)?),
            ["clock", "mode"] => {
                let mode = s(0)?.to_ascii_lowercase();
                if !["auto", "manual"].contains(&mode.as_str()) {
                    bail!("mode is auto or manual");
                }
                patch(json!({ "clock": { "mode": mode } }))?;
            }
            ["clock", "source"] => {
                let src = s(0)?.to_ascii_lowercase();
                if !["console", "pi", "dante"].contains(&src.as_str()) {
                    bail!("source is console, pi or dante");
                }
                patch(json!({ "clock": { "mode": "manual", "source": src } }))?;
            }
            ["mixer", "enabled"] => {
                patch(json!({ "mixer": { "enabled": b(0)? } }))?;
            }
            ["mixer", which, "eq", what] => {
                let output = which.strip_prefix("out").and_then(|o| o.parse::<usize>().ok()).ok_or_else(|| anyhow!("EQ is on out1-out4"))?;
                let eq = |band, gain_db, bands, on| agent(Request::MixerEq { output, band, gain_db, bands, on });
                match *what {
                    "on" => eq(None, None, None, Some(b(0)?))?,
                    "flat" => eq(None, None, Some(vec![0.0; dc_proto::config::EQ_BANDS]), None)?,
                    band => eq(Some(band.parse().map_err(|_| anyhow!("EQ band is 1-24, on or flat"))?), Some(f(0)?), None, None)?,
                };
            }
            ["mixer", which, what] => {
                let (input, output) = dc_proto::config::mixer_target(which)
                    .ok_or_else(|| anyhow!("mixer target is 1-8, master or out1-out4"))?
                    .fields();
                let (gain_db, mute) = match *what {
                    "gain" => (Some(f(0)?), None),
                    "mute" => (None, Some(b(0)?)),
                    _ => bail!("use .../gain or .../mute"),
                };
                agent(Request::Mixer { input, output, gain_db, mute })?;
            }
            ["spotify"] => {
                patch(json!({ "spotify": { "enabled": b(0)? } }))?;
            }
            _ => bail!("unknown address"),
        }
        Ok(None)
    }

    /// Every feedback value now.
    fn feedback(&self) -> Vec<(String, Arg)> {
        let mut v = vec![("/dc/preset/current".to_owned(), Arg::Str(self.hub.current_preset().unwrap_or_default()))];
        if let Ok(cfg) = agent(Request::GetConfig) {
            let c = &cfg;
            let st = |p: &str| Arg::Str(c.pointer(p).and_then(Value::as_str).unwrap_or("").to_owned());
            v.push(("/dc/clock/mode".into(), st("/clock/mode")));
            v.push(("/dc/clock/source".into(), st("/clock/source")));
            v.push(("/dc/spotify".into(), Arg::Int(c.pointer("/spotify/enabled").and_then(Value::as_bool).unwrap_or(false) as i64)));
            v.push(("/dc/mixer/enabled".into(), Arg::Int(c.pointer("/mixer/enabled").and_then(Value::as_bool).unwrap_or(false) as i64)));
        }
        if let Ok(st) = agent(Request::Status) {
            v.push(("/dc/clock/active".into(), Arg::Str(st.pointer("/ptp/active").and_then(Value::as_str).unwrap_or("").to_owned())));
            v.push(("/dc/console".into(), Arg::Int((st.pointer("/bridge/console").and_then(Value::as_str) == Some("streaming")) as i64)));
            let mixer = st.pointer("/devices/devices").and_then(Value::as_array).and_then(|d| d.iter().find(|x| x["kind"] == "mixer")).map(|x| x["mixer"].clone());
            if let Some(m) = mixer {
                for (i, input) in m["inputs"].as_array().into_iter().flatten().enumerate() {
                    v.push((format!("/dc/mixer/{}/gain", i + 1), Arg::Float(input["gain_db"].as_f64().unwrap_or(0.0))));
                    v.push((format!("/dc/mixer/{}/mute", i + 1), Arg::Int(input["mute"].as_bool().unwrap_or(false) as i64)));
                }
                v.push(("/dc/mixer/master/gain".into(), Arg::Float(m["master_db"].as_f64().unwrap_or(0.0))));
                v.push(("/dc/mixer/master/mute".into(), Arg::Int(m["master_mute"].as_bool().unwrap_or(false) as i64)));
                for (o, out) in m["outputs"].as_array().into_iter().flatten().enumerate() {
                    v.push((format!("/dc/mixer/out{}/gain", o + 1), Arg::Float(out["gain_db"].as_f64().unwrap_or(0.0))));
                    v.push((format!("/dc/mixer/out{}/mute", o + 1), Arg::Int(out["mute"].as_bool().unwrap_or(false) as i64)));
                }
            }
        }
        v
    }

    fn send_all_feedback(&self, to: SocketAddr) {
        for (addr, arg) in self.feedback() {
            self.send(to, &addr, &[arg]);
        }
    }

    fn feedback_loop(&self) {
        loop {
            std::thread::sleep(FEEDBACK_EVERY);
            let clients: Vec<SocketAddr> = {
                let mut c = self.clients.lock().unwrap();
                c.retain(|_, t| t.elapsed() < CLIENT_TTL);
                c.keys().copied().collect()
            };
            if clients.is_empty() {
                continue;
            }
            let now = self.feedback();
            let changed: Vec<(String, Arg)> = {
                let mut sent = self.sent.lock().unwrap();
                now.into_iter()
                    .filter(|(k, v)| {
                        let new = sent.get(k) != Some(v);
                        if new {
                            sent.insert(k.clone(), v.clone());
                        }
                        new
                    })
                    .collect()
            };
            for to in &clients {
                for (addr, arg) in &changed {
                    self.send(*to, addr, std::slice::from_ref(arg));
                }
            }
        }
    }
}

fn agent(req: Request) -> Result<Value> {
    agent_client::call(&req)
}

fn patch(p: Value) -> Result<Value> {
    agent(Request::Patch { patch: p })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        let args = vec![Arg::Str("X32".into()), Arg::Int(3), Arg::Float(-6.5), Arg::Bool(true)];
        let b = encode("/dc/route", &args);
        assert_eq!(b.len() % 4, 0);
        let mut out = vec![];
        parse(&b, &mut out).unwrap();
        assert_eq!(out, vec![Message { addr: "/dc/route".into(), args }]);
    }

    #[test]
    fn bundles_and_bad_packets() {
        let m1 = encode("/dc/status", &[]);
        let m2 = encode("/dc/spotify", &[Arg::Int(1)]);
        let mut b = b"#bundle\0".to_vec();
        b.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 1]);
        for m in [&m1, &m2] {
            b.extend_from_slice(&(m.len() as u32).to_be_bytes());
            b.extend_from_slice(m);
        }
        let mut out = vec![];
        parse(&b, &mut out).unwrap();
        assert_eq!(out.len(), 2);
        assert_eq!(out[1].args, vec![Arg::Int(1)]);
        assert!(parse(b"nope\0\0\0\0", &mut vec![]).is_none());
        assert!(parse(&b[..b.len() - 2], &mut vec![]).is_none());
    }

    #[test]
    fn args_coerce() {
        assert_eq!(Arg::Str("on".into()).as_bool(), Some(true));
        assert_eq!(Arg::Float(0.2).as_bool(), Some(false));
        assert_eq!(Arg::Str("-3".into()).as_f64(), Some(-3.0));
        assert_eq!(Arg::Int(7).as_str(), "7");
    }
}
