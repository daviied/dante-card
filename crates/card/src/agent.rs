//! The agent, run by `dante-card agent` (dante-card-agent.service): the only writer of the
//! settings file and the web container's way into the native side. It serves
//! [`AGENT_SOCKET`] (root and group `dante-card` only), gathers every service's status, applies
//! settings patches, forwards Bluetooth and live mixer requests to the devices service, and
//! starts, stops and restarts the native services.

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use dc_proto::agent::{self, Request, Response, AGENT_SOCKET, DEVICES_SOCKET, MAX_LINE, SERVICES};
use dc_proto::config::{find_mix_preset, merge_patch, valid_device_name, Config, MixPreset, MixPresetInput, MixTarget, OutputEq, CONFIG_PATH};
use log::{info, warn};
use serde_json::{json, Value};

/// Root only: holds the Soloist API key.
pub const SPOTIFY_ENV: &str = "/etc/dante-card/spotify.env";
const SPOTIFY_UNIT: &str = "dante-card-spotify.service";
const SOCKET_GROUP: &str = "dante-card";
/// Live mixer moves are saved this long after the last one (fewer writes to the SD card).
const MIXER_SAVE_DELAY: Duration = Duration::from_secs(2);

struct State {
    /// Serialises read-modify-write of the settings file.
    lock: Mutex<()>,
    /// A live mixer change waiting to be saved, and when.
    mixer_dirty: Mutex<Option<(Instant, Value)>>,
}

pub fn run(running: Arc<AtomicBool>) -> Result<()> {
    let _ = std::fs::create_dir_all(agent::RUN_DIR);
    let _ = std::fs::create_dir_all("/etc/dante-card");
    let state = Arc::new(State { lock: Mutex::new(()), mixer_dirty: Mutex::new(None) });
    // Bring Spotify's service in line with the settings at start.
    if let Ok(cfg) = Config::load(CONFIG_PATH) {
        sync_spotify(&cfg);
    }
    let _ = std::fs::remove_file(AGENT_SOCKET);
    let listener = UnixListener::bind(AGENT_SOCKET).with_context(|| format!("cannot listen on {AGENT_SOCKET}"))?;
    restrict_socket(AGENT_SOCKET);
    {
        let state = state.clone();
        std::thread::Builder::new().name("accept".into()).spawn(move || {
            for stream in listener.incoming().flatten() {
                let state = state.clone();
                let _ = std::thread::Builder::new().name("conn".into()).spawn(move || {
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
                    let Ok(mut w) = stream.try_clone() else { return };
                    let mut line = String::new();
                    if BufReader::new(stream.take(MAX_LINE as u64)).read_line(&mut line).is_err() || line.is_empty() {
                        return;
                    }
                    let reply = match serde_json::from_str::<Request>(&line) {
                        Ok(req) => handle(&state, req).unwrap_or_else(|e| Response::err(format!("{e:#}"))),
                        Err(e) => Response::err(format!("bad request: {e}")),
                    };
                    let _ = w.write_all(format!("{}\n", serde_json::to_string(&reply).unwrap_or_default()).as_bytes());
                });
            }
        })?;
    }
    info!("agent listening on {AGENT_SOCKET}");
    while running.load(Ordering::Relaxed) {
        std::thread::sleep(Duration::from_millis(250));
        flush_mixer(&state, false);
    }
    flush_mixer(&state, true);
    let _ = std::fs::remove_file(AGENT_SOCKET);
    Ok(())
}

/// Mode 0660, group `dante-card` (the web container runs with that group).
fn restrict_socket(path: &str) {
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o660));
    let Ok(cpath) = std::ffi::CString::new(path) else { return };
    let Ok(cgroup) = std::ffi::CString::new(SOCKET_GROUP) else { return };
    // SAFETY: getgrnam returns a pointer into static storage that is read at once.
    unsafe {
        let g = libc::getgrnam(cgroup.as_ptr());
        if g.is_null() {
            warn!("group {SOCKET_GROUP} does not exist; only root can use {path}");
            return;
        }
        if libc::chown(cpath.as_ptr(), 0, (*g).gr_gid) != 0 {
            warn!("cannot give {path} to group {SOCKET_GROUP}: {}", std::io::Error::last_os_error());
        }
    }
}

fn handle(state: &State, req: Request) -> Result<Response> {
    Ok(match req {
        Request::Status => Response::ok(status()),
        Request::GetConfig => Response::ok(serde_json::to_value(load()?)?),
        Request::Patch { patch } => Response::ok(serde_json::to_value(patch_config(state, &patch)?)?),
        Request::Mixer { input, output, gain_db, mute } => {
            let t = MixTarget::from_request(input, output).map_err(|e| anyhow!(e))?;
            let reply = forward(&Request::Mixer { input, output, gain_db, mute });
            if reply.ok {
                note_mixer(state, t, gain_db, mute);
            }
            reply
        }
        Request::MixerEq { output, band, gain_db, bands, on } => {
            let reply = forward(&Request::MixerEq { output, band, gain_db, bands: bands.clone(), on });
            if reply.ok {
                note_eq(state, output, band.zip(gain_db), bands.as_deref(), on);
            }
            reply
        }
        Request::MixerNote { input, output, gain_db, mute } => {
            note_mixer(state, MixTarget::from_request(input, output).map_err(|e| anyhow!(e))?, gain_db, mute);
            Response::ok(Value::Null)
        }
        Request::MixPresetSave { name } => Response::ok(serde_json::to_value(mix_preset_save(state, &name)?)?),
        Request::MixPresetRecall { name } => Response::ok(json!({ "recalled": mix_preset_recall(state, &name)? })),
        Request::MixPresetDelete { name } => {
            edit_config(state, |c| {
                c.mixer_presets.retain(|p| p.name != name);
                // Buttons for it would do nothing.
                c.mixer_midi.map.retain(|e| !(e.action == dc_proto::config::MidiAction::MixPreset && e.preset.as_deref() == Some(name.as_str())));
            })?;
            Response::ok(Value::Null)
        }
        Request::MidiEvent => Response::ok(
            dc_core::status::read(&agent::status_path("devices"), 5000).and_then(|v| v.pointer("/mixer_midi/event").cloned()).unwrap_or(Value::Null),
        ),
        r @ (Request::MixerLearn { .. }
        | Request::BtList
        | Request::BtPairable { .. }
        | Request::BtPair { .. }
        | Request::BtConnect { .. }
        | Request::BtDisconnect { .. }
        | Request::BtForget { .. }
        | Request::BtUpdate { .. }) => forward(&r),
        Request::SpotifyKey { key } => {
            set_spotify_key(&key)?;
            if let Ok(cfg) = Config::load(CONFIG_PATH) {
                if cfg.spotify.enabled {
                    systemctl(&["restart", SPOTIFY_UNIT]);
                }
            }
            Response::ok(json!({ "key_set": !key.trim().is_empty() }))
        }
        Request::Restart { service } => {
            let unit = agent::unit_of(&service).ok_or_else(|| anyhow!("unknown service {service}"))?;
            if service == "agent" {
                // Answer first; systemd restarts us.
                std::thread::spawn(|| {
                    std::thread::sleep(Duration::from_millis(300));
                    std::process::exit(0);
                });
            } else {
                systemctl(&["restart", "--no-block", unit]);
            }
            Response::ok(json!({ "restarting": unit }))
        }
        Request::Log { service, lines } => {
            let unit = agent::unit_of(&service).ok_or_else(|| anyhow!("unknown service {service}"))?;
            let n = lines.clamp(1, 500).to_string();
            let out = Command::new("journalctl").args(["-u", unit, "-n", &n, "--no-pager", "-o", "short-iso"]).output()?;
            Response::ok(json!({ "unit": unit, "text": String::from_utf8_lossy(&out.stdout) }))
        }
    })
}

/// Asks the devices service.
fn forward(req: &Request) -> Response {
    agent::call(DEVICES_SOCKET, req, Duration::from_secs(5))
        .unwrap_or_else(|e| Response::err(format!("the devices service does not answer ({e}); is dante-card-devices running?")))
}

/// Read, change and save the settings file under the lock.
fn edit_config(state: &State, f: impl FnOnce(&mut Config)) -> Result<()> {
    let _g = state.lock.lock().unwrap();
    let mut cfg = load()?;
    f(&mut cfg);
    save(&cfg)
}

fn mix_preset_save(state: &State, name: &str) -> Result<MixPreset> {
    let name = name.trim();
    if name.is_empty() || name.chars().count() > 64 {
        bail!("a preset name is 1-64 characters");
    }
    // An empty change returns the live levels.
    let r = forward(&Request::Mixer { input: None, output: None, gain_db: None, mute: None });
    if !r.ok {
        bail!(r.error.unwrap_or_else(|| "the mixer does not answer".into()));
    }
    let m = r.data;
    let faders = |list: &str| -> Vec<MixPresetInput> {
        m[list]
            .as_array()
            .map(|a| a.iter().map(|i| MixPresetInput { gain_db: i["gain_db"].as_f64().unwrap_or(0.0), mute: i["mute"].as_bool().unwrap_or(false) }).collect())
            .unwrap_or_default()
    };
    let preset = MixPreset {
        name: name.to_owned(),
        inputs: faders("inputs"),
        outputs: faders("outputs"),
        master_db: m["master_db"].as_f64().unwrap_or(0.0),
        master_mute: m["master_mute"].as_bool().unwrap_or(false),
        eq: m["outputs"]
            .as_array()
            .map(|a| a.iter().filter_map(|o| serde_json::from_value::<OutputEq>(o["eq"].clone()).ok()).collect())
            .unwrap_or_default(),
    };
    edit_config(state, |c| match c.mixer_presets.iter_mut().find(|p| p.name == preset.name) {
        Some(p) => *p = preset.clone(),
        None => c.mixer_presets.push(preset.clone()),
    })?;
    info!("mix preset \"{}\" saved", preset.name);
    Ok(preset)
}

fn mix_preset_recall(state: &State, key: &str) -> Result<String> {
    let cfg = load()?;
    let p = find_mix_preset(&cfg.mixer_presets, key).ok_or_else(|| anyhow!("no mix preset {key}"))?.clone();
    let mut sets: Vec<(MixTarget, f64, bool)> = p.inputs.iter().enumerate().map(|(i, x)| (MixTarget::Input(i + 1), x.gain_db, x.mute)).collect();
    sets.extend(p.outputs.iter().enumerate().map(|(o, x)| (MixTarget::Output(o + 1), x.gain_db, x.mute)));
    sets.push((MixTarget::Master, p.master_db, p.master_mute));
    for (t, g, m) in sets {
        // Presets saved with more faders than the mixer has: skip the extra ones.
        let (input, output) = t.fields();
        if MixTarget::from_request(input, output).is_err() {
            continue;
        }
        let r = forward(&Request::Mixer { input, output, gain_db: Some(g), mute: Some(m) });
        if !r.ok {
            bail!(r.error.unwrap_or_else(|| "the mixer does not answer".into()));
        }
        note_mixer(state, t, Some(g), Some(m));
    }
    for (o, e) in p.eq.iter().enumerate() {
        let r = forward(&Request::MixerEq { output: o + 1, band: None, gain_db: None, bands: Some(e.bands.clone()), on: Some(e.on) });
        if !r.ok {
            bail!(r.error.unwrap_or_else(|| "the mixer does not answer".into()));
        }
        note_eq(state, o + 1, None, Some(&e.bands), Some(e.on));
    }
    info!("mix preset \"{}\" recalled", p.name);
    Ok(p.name)
}

fn load() -> Result<Config> {
    let mut c = Config::load(CONFIG_PATH).map_err(|e| anyhow!(e))?;
    c.sanitize();
    Ok(c)
}

fn save(cfg: &Config) -> Result<()> {
    let tmp = format!("{CONFIG_PATH}.tmp");
    let mut text = serde_json::to_string_pretty(cfg)?;
    text.push('\n');
    std::fs::write(&tmp, text).with_context(|| format!("cannot write {tmp}"))?;
    std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o644))?;
    std::fs::rename(&tmp, CONFIG_PATH).with_context(|| format!("cannot replace {CONFIG_PATH}"))?;
    Ok(())
}

/// Applies a merge patch; refuses settings that do not parse or clash.
fn patch_config(state: &State, patch: &Value) -> Result<Config> {
    let _g = state.lock.lock().unwrap();
    let old = load()?;
    let mut v = serde_json::to_value(&old)?;
    merge_patch(&mut v, patch);
    let mut new: Config = serde_json::from_value(v).context("invalid settings")?;
    let names = [&new.bridge.name, &new.usb_audio.name, &new.spotify.name, &new.mixer.name];
    for n in names {
        if !valid_device_name(n) {
            bail!("\"{n}\" is not a valid Dante name (1-31 letters, digits and '-')");
        }
    }
    for (i, a) in names.iter().enumerate() {
        if names[i + 1..].iter().any(|b| b.eq_ignore_ascii_case(a)) {
            bail!("two Dante devices here would be called \"{a}\"");
        }
    }
    let notes = new.sanitize();
    if !notes.is_empty() {
        bail!("invalid settings: {}", notes.join("; "));
    }
    save(&new)?;
    if new.spotify != old.spotify {
        sync_spotify(&new);
    }
    if new.bluetooth.enabled != old.bluetooth.enabled {
        info!("Bluetooth {}", if new.bluetooth.enabled { "on" } else { "off" });
    }
    Ok(new)
}

/// Remembers a live mixer change for the delayed save.
fn note_mixer(state: &State, t: MixTarget, gain_db: Option<f64>, mute: Option<bool>) {
    if gain_db.is_none() && mute.is_none() {
        return;
    }
    let mut d = state.mixer_dirty.lock().unwrap();
    let mut patch = d.take().map(|(_, p)| p).unwrap_or_else(|| json!({}));
    match t {
        MixTarget::Master => {
            if let Some(g) = gain_db {
                patch["master_db"] = g.into();
            }
            if let Some(m) = mute {
                patch["master_mute"] = m.into();
            }
        }
        MixTarget::Input(i) | MixTarget::Output(i) => {
            let list = if matches!(t, MixTarget::Input(_)) { "inputs" } else { "outputs" };
            let e = &mut patch[list][(i - 1).to_string()];
            if let Some(g) = gain_db {
                e["gain_db"] = g.into();
            }
            if let Some(m) = mute {
                e["mute"] = m.into();
            }
        }
    }
    *d = Some((Instant::now() + MIXER_SAVE_DELAY, patch));
}

/// Remembers a live EQ change for the delayed save. Bands are keyed by 0-based index.
fn note_eq(state: &State, output: usize, one: Option<(usize, f64)>, bands: Option<&[f64]>, on: Option<bool>) {
    let mut d = state.mixer_dirty.lock().unwrap();
    let mut patch = d.take().map(|(_, p)| p).unwrap_or_else(|| json!({}));
    let e = &mut patch["eq"][output.saturating_sub(1).to_string()];
    for (i, g) in bands.unwrap_or(&[]).iter().enumerate() {
        e["bands"][i.to_string()] = (*g).into();
    }
    if let Some((b, g)) = one {
        e["bands"][b.saturating_sub(1).to_string()] = g.into();
    }
    if let Some(on) = on {
        e["on"] = on.into();
    }
    *d = Some((Instant::now() + MIXER_SAVE_DELAY, patch));
}

/// Saves pending mixer levels once they have been still for a moment (or now, at exit).
fn flush_mixer(state: &State, now: bool) {
    let pending = {
        let mut d = state.mixer_dirty.lock().unwrap();
        match &*d {
            Some((due, _)) if now || Instant::now() >= *due => d.take().map(|(_, p)| p),
            _ => None,
        }
    };
    let Some(p) = pending else { return };
    let _g = state.lock.lock().unwrap();
    let result = load().and_then(|mut cfg| {
        apply_mixer_patch(&mut cfg, &p);
        save(&cfg)
    });
    if let Err(e) = result {
        warn!("cannot save mixer levels: {e:#}");
    }
}

/// `inputs` in the pending patch is keyed by 0-based index.
fn apply_mixer_patch(cfg: &mut Config, p: &Value) {
    cfg.sanitize();
    let m = &mut cfg.mixer;
    if let Some(g) = p["master_db"].as_f64() {
        m.master_db = g;
    }
    if let Some(b) = p["master_mute"].as_bool() {
        m.master_mute = b;
    }
    for (list, faders) in [("inputs", &mut m.inputs), ("outputs", &mut m.outputs)] {
        for (k, e) in p[list].as_object().into_iter().flatten() {
            let Some(f) = k.parse::<usize>().ok().and_then(|i| faders.get_mut(i)) else { continue };
            if let Some(g) = e["gain_db"].as_f64() {
                f.gain_db = g;
            }
            if let Some(b) = e["mute"].as_bool() {
                f.mute = b;
            }
        }
    }
    for (k, e) in p["eq"].as_object().into_iter().flatten() {
        let Some(q) = k.parse::<usize>().ok().and_then(|i| m.eq.get_mut(i)) else { continue };
        if let Some(b) = e["on"].as_bool() {
            q.on = b;
        }
        for (i, g) in e["bands"].as_object().into_iter().flatten() {
            if let (Some(slot), Some(g)) = (i.parse::<usize>().ok().and_then(|i| q.bands.get_mut(i)), g.as_f64()) {
                *slot = g;
            }
        }
    }
    cfg.sanitize();
}

fn systemctl(args: &[&str]) {
    match Command::new("systemctl").args(args).status() {
        Ok(s) if s.success() => {}
        Ok(s) => warn!("systemctl {}: {s}", args.join(" ")),
        Err(e) => warn!("systemctl {}: {e}", args.join(" ")),
    }
}

fn spotify_key() -> Option<String> {
    let text = std::fs::read_to_string(SPOTIFY_ENV).ok()?;
    text.lines().find_map(|l| l.strip_prefix("SOLOIST_API_KEY=")).map(str::to_owned).filter(|k| !k.is_empty())
}

/// Writes the env file the Spotify service reads (Connect name and API key).
fn write_spotify_env(connect_name: &str, key: &str) -> Result<()> {
    let tmp = format!("{SPOTIFY_ENV}.tmp");
    // systemd EnvironmentFile: quote the name, which may hold spaces.
    let name = connect_name.replace(['"', '\\', '\n'], "");
    {
        let mut f = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode_600().open(&tmp)?;
        write!(f, "# Written by dante-card agent.\nSPOTIFY_NAME=\"{name}\"\nSOLOIST_API_KEY={key}\n")?;
    }
    std::fs::rename(&tmp, SPOTIFY_ENV)?;
    Ok(())
}

trait Mode600 {
    fn mode_600(&mut self) -> &mut Self;
}

impl Mode600 for std::fs::OpenOptions {
    fn mode_600(&mut self) -> &mut Self {
        std::os::unix::fs::OpenOptionsExt::mode(self, 0o600)
    }
}

fn set_spotify_key(key: &str) -> Result<()> {
    let key = key.trim();
    if key.chars().any(|c| c.is_whitespace() || c.is_control() || c == '"') || key.len() > 512 {
        bail!("that does not look like an API key");
    }
    let cfg = load()?;
    write_spotify_env(&cfg.spotify.connect_name, key)
}

/// Starts or stops the Spotify service to match the settings, and keeps its Connect name.
fn sync_spotify(cfg: &Config) {
    let key = spotify_key().unwrap_or_default();
    if let Err(e) = write_spotify_env(&cfg.spotify.connect_name, &key) {
        warn!("cannot write {SPOTIFY_ENV}: {e:#}");
    }
    if cfg.spotify.enabled {
        systemctl(&["enable", "--now", SPOTIFY_UNIT]);
        systemctl(&["try-restart", SPOTIFY_UNIT]);
    } else {
        systemctl(&["disable", "--now", SPOTIFY_UNIT]);
    }
}

/// Every service's state from one `systemctl` run (it prints one line per unit, in order),
/// kept for a second: each open page asks every 1.5 s.
fn service_states() -> serde_json::Map<String, Value> {
    static CACHE: Mutex<Option<(Instant, serde_json::Map<String, Value>)>> = Mutex::new(None);
    let mut c = CACHE.lock().unwrap();
    if let Some((at, m)) = &*c {
        if at.elapsed() < Duration::from_secs(1) {
            return m.clone();
        }
    }
    let out = Command::new("systemctl")
        .arg("is-active")
        .args(SERVICES.iter().map(|(_, u)| *u))
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default();
    let mut lines = out.lines();
    let m: serde_json::Map<String, Value> =
        SERVICES.iter().map(|(s, _)| (s.to_string(), lines.next().unwrap_or("unknown").trim().into())).collect();
    *c = Some((Instant::now(), m.clone()));
    m
}

/// Everything the web UI shows, in one object.
fn status() -> Value {
    let read = |s: &str| dc_core::status::read(&agent::status_path(s), 5000).unwrap_or(Value::Null);
    let services = service_states();
    json!({
        "bridge": read("bridge"),
        "devices": read("devices"),
        "ptp": read("ptp"),
        "midi": read("midi"),
        "services": services,
        "spotify_key_set": spotify_key().is_some(),
        "host": hostname(),
        "version": env!("CARGO_PKG_VERSION"),
    })
}

fn hostname() -> String {
    std::fs::read_to_string("/etc/hostname").map(|s| s.trim().to_owned()).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mixer_patch_applies_by_index() {
        let mut c = Config::default();
        let p = json!({ "master_db": -3.0, "inputs": { "1": { "gain_db": -10.0, "mute": true } } });
        apply_mixer_patch(&mut c, &p);
        assert_eq!(c.mixer.master_db, -3.0);
        assert_eq!(c.mixer.inputs[1].gain_db, -10.0);
        assert!(c.mixer.inputs[1].mute && !c.mixer.inputs[0].mute);
        let p = json!({ "eq": { "2": { "on": false, "bands": { "23": 30.0, "0": -4.5 } } } });
        apply_mixer_patch(&mut c, &p);
        let e = &c.mixer.eq[2];
        assert!(!e.on && e.bands[0] == -4.5 && e.bands[23] == 12.0 && e.bands[1] == 0.0);
    }
}
