"use strict";
// Dante Card pages: Card (status, clock, services), Mixer and Sources (USB card, Spotify,
// Bluetooth, MIDI, console). Everything goes to the native agent through POST /api/card.

const C = { status: null, config: null, bt: null, timer: null, editing: false };
const CARD_VIEWS = { card: renderCard, mixer: renderMixer, sources: renderSources };

const agent = (op, args = {}) => api("/api/card", { op, ...args });

function cardActive() {
  return S.view in CARD_VIEWS || S.view === "presets";
}

async function cardPoll() {
  clearTimeout(C.timer);
  try {
    C.status = await agent("status");
    if (!C.config) C.config = await agent("get_config");
    if (S.view === "sources") C.bt = await agent("bt_list").catch((e) => ({ error: e.message }));
    if (S.view in CARD_VIEWS) CARD_VIEWS[S.view]();
    else if (S.view === "presets") renderPresets();
  } catch (e) {
    if (!$("#login").hidden) return;
    if (cardActive()) $(`#view-${S.view} .card-err`)?.replaceChildren(e.message);
  }
  C.timer = setTimeout(cardPoll, cardActive() && !document.hidden ? 1500 : 15000);
}

async function cardAct(fn, okMessage) {
  try {
    await fn();
    if (okMessage) toast(okMessage);
  } catch (e) {
    toast(e.message, true);
  }
  C.config = null;
  // Now, and once more when the services have taken the change.
  cardPoll().then(() => {
    clearTimeout(C.timer);
    C.timer = setTimeout(cardPoll, 400);
  });
}

const patch = (p, msg = "Saved") => cardAct(() => agent("patch", { patch: p }), msg);

const get = (obj, path) => path.split(".").reduce((o, k) => (o == null ? undefined : o[k]), obj);
const fmt = (v, d = 1) => (typeof v === "number" ? v.toFixed(d) : "–");
const db = (v) => (typeof v !== "number" || v <= -89.5 ? "−∞" : `${v > 0 ? "+" : ""}${v.toFixed(1)}`);
const stateTag = (s, good = ["streaming", "running", "active", "connected", "leader", "follower"]) =>
  `<span class="tag ${good.includes(s) ? "good" : s ? "bad" : ""}">${esc(s || "unknown")}</span>`;

// ---- Card --------------------------------------------------------------------------------

function renderCard() {
  const st = C.status;
  const root = $("#card-body");
  if (!st) {
    root.innerHTML = `<div class="card empty card-err">Connecting to the Dante Card…</div>`;
    return;
  }
  if (root.contains(document.activeElement) && document.activeElement.tagName === "SELECT") return;
  const b = st.bridge || {};
  const p = st.ptp || {};
  const want = C.config?.clock || {};
  const sel = want.mode === "auto" ? "auto" : want.source;
  const clockBtn = (k, label) => `<button class="btn small ${sel === k ? "accent" : ""}" data-clock="${k}">${label}</button>`;
  const devices = st.devices?.devices || [];
  const services = Object.entries(st.services || {});
  root.innerHTML = `
  <div class="cards">
    <div class="card">
      <h3>Console ${stateTag(b.console)}</h3>
      <div class="meta">Dante device “${esc(b.name || "?")}” · ${b.channels ?? "?"} channels each way</div>
      <div class="kv">
        <span>Card</span><b>${esc(b.card?.device || b.card?.problem || "–")}</b>
        <span>USB clock</span><b>${fmt(b.usb_to_dante?.ppm, 2)} ppm</b>
        <span>Dante clock</span><b>${b.clock_ok ? "OK" : "no clock"}</b>
        <span>Dropouts</span><b>${b.xruns ?? 0}</b>
        <span>DSP load</span><b>${fmt(b.dsp != null ? b.dsp * 100 : null, 0)} %</b>
      </div>
    </div>
    <div class="card">
      <h3>Clock ${stateTag(p.role)}</h3>
      <div class="actions">${clockBtn("auto", "Auto")}${clockBtn("console", "Console")}${clockBtn("pi", "Pi")}${clockBtn("dante", "Dante device")}</div>
      <div class="kv">
        <span>Source now</span><b>${esc(p.active || "–")}</b>
        ${p.pending ? `<span>Changing to</span><b>${esc(p.pending.source)} in ${p.pending.in_s} s</b>` : ""}
        <span>Leader</span><b>${p.leader ? (p.leader.self ? "this Pi" : esc(p.leader.ip)) : "–"}</b>
        <span>Rate</span><b>${fmt(p.freq_ppm, 2)} ppm${p.console_locked ? " · locked to console" : ""}</b>
        <span>Other leaders</span><b>${(p.leaders || []).map((l) => esc(l.ip) + (l.better ? " (better)" : "")).join(", ") || "none"}</b>
      </div>
      <p class="meta">Auto: another Dante leader if one is better, else the console when it streams, else the Pi.</p>
    </div>
    <div class="card">
      <h3>Services</h3>
      <div class="kv">${services.map(([s, v]) => `<span>${esc(s)}</span><b>${stateTag(v)} <button class="btn link" data-restart="${esc(s)}">restart</button> <button class="btn link" data-log="${esc(s)}">log</button></b>`).join("")}</div>
      <p class="meta">${esc(st.host)} · v${esc(st.version)}</p>
    </div>
  </div>
  <h3 class="section">Dante devices on this card</h3>
  <div class="cards">${devices.map(deviceCard).join("") || `<div class="card empty">No extra devices running (turn them on in Sources).</div>`}</div>
  <div class="card-err muted"></div>`;
}

function deviceCard(d) {
  const dir = (label, x) => (x ? `<span>${label}</span><b>${stateTag(x.state)} ${esc(x.device || "")}${x.message ? ` <span class="muted">${esc(x.message)}</span>` : ""}</b>` : "");
  return `<div class="card"><h3>${esc(d.name)} <span class="tag">${esc(d.kind.replace("_", " "))}</span></h3>
    <div class="meta">${d.rx_channels} receive · ${d.tx_channels} transmit · Dante ${esc(d.dante)}</div>
    <div class="kv">${dir("Plays to", d.output)}${dir("Records from", d.input)}</div></div>`;
}

$("#card-body").addEventListener("click", async (e) => {
  const c = e.target.closest("[data-clock]")?.dataset.clock;
  if (c) patch({ clock: c === "auto" ? { mode: "auto" } : { mode: "manual", source: c } }, "Clock changed");
  const r = e.target.closest("[data-restart]")?.dataset.restart;
  if (r && confirm(`Restart ${r}?${r === "bridge" ? " Console audio stops for a few seconds." : ""}`)) cardAct(() => agent("restart", { service: r }), `Restarting ${r}`);
  const l = e.target.closest("[data-log]")?.dataset.log;
  if (l) {
    try {
      const out = await agent("log", { service: l, lines: 200 });
      openSheet(`Log: ${l}`, `<pre class="log">${esc(out.text || "(empty)")}</pre>`);
      const pre = $("#sheet pre");
      pre.scrollTop = pre.scrollHeight;
    } catch (ex) {
      toast(ex.message, true);
    }
  }
});

// ---- Mixer -------------------------------------------------------------------------------

const FADER_MIN = -60;
const mixerStatus = () => C.live || (C.status?.devices?.devices || []).find((d) => d.kind === "mixer")?.mixer;

// Mixer page: live levels straight from the mixer, 5 times a second (MIDI and OSC moves show
// at once; the full status comes every 1.5 s).
async function mixerLive() {
  clearTimeout(C.liveTimer);
  if (S.view === "mixer" && !document.hidden && C.config?.mixer?.enabled) {
    try {
      C.live = await agent("mixer");
      updateStrips($("#mixer-body"), C.live);
      updateEqSheet(C.live);
    } catch {
      C.live = null;
    }
  } else C.live = null;
  C.liveTimer = setTimeout(mixerLive, S.view === "mixer" ? 200 : 1000);
}
mixerLive();

const midiMap = () => C.status?.devices?.mixer_midi?.map || C.config?.mixer_midi?.map || [];
const ctlName = (e) => (e.kind === "cc" ? `CC${e.number}` : e.kind === "pb" ? `PB${e.channel + 1}` : `N${e.number}`);

// A MIDI learn button: for a strip (key = "1".."8"/"master"), or a preset (action
// "route_preset"/"mix_preset" and its name).
function learnBtn(key, action, preset = null) {
  const t = preset ? "" : String(key);
  const m = midiMap().find((e) => e.target === t && e.action === action && (e.preset || null) === preset);
  const l = C.status?.devices?.mixer_midi?.learning;
  const on = l && l.target === t && l.action === action && (l.preset || null) === preset;
  const idle = action === "gain" ? "MIDI fader" : action === "mute" ? "MIDI mute" : "MIDI button";
  return `<button class="btn link learn ${on ? "on" : ""}" data-learn="${esc(t)}" data-action="${action}" ${preset ? `data-preset="${esc(preset)}"` : ""} title="Learn a MIDI ${action === "gain" ? "fader or knob" : "button"}">${on ? "press it…" : m ? ctlName(m) : idle}</button>`;
}

function learnClick(lb) {
  const l = C.status?.devices?.mixer_midi?.learning;
  const preset = lb.dataset.preset || null;
  const same = l && l.target === lb.dataset.learn && l.action === lb.dataset.action && (l.preset || null) === preset;
  return cardAct(() => agent("mixer_learn", same ? {} : { target: lb.dataset.learn || null, action: lb.dataset.action, preset }));
}

function learningText(l) {
  if (l.action === "route_preset") return `Press a button for routing preset “${esc(l.preset)}”…`;
  if (l.action === "mix_preset") return `Press a button for mix preset “${esc(l.preset)}”…`;
  return `Move a ${l.action === "gain" ? "fader or knob" : "button"} for ${targetName(l.target)}…`;
}

// Strip keys: "1".."8" inputs, "master", "out1".."out4" outputs.
const targetName = (k) => (k === "master" ? "Master" : String(k).startsWith("out") ? "Out " + esc(String(k).slice(3)) : "Input " + esc(k));
const targetArgs = (k) => (k === "master" ? { input: null } : String(k).startsWith("out") ? { output: +String(k).slice(3) } : { input: +k });
function stripStatus(m, k) {
  if (k === "master") return { gain_db: m.master_db, mute: m.master_mute, peak_db: m.out_peak_db };
  if (k.startsWith("out")) return m.outputs?.[+k.slice(3) - 1];
  return m.inputs?.[k - 1];
}

function strip(key, label, gain, mute, peaks) {
  const v = gain <= -89.5 ? FADER_MIN : Math.max(FADER_MIN, gain);
  const out = String(key).startsWith("out");
  return `<div class="strip ${out ? "out" : ""}" data-input="${key}">
    <input class="label" value="${esc(label)}" ${key === "master" ? "disabled" : ""} maxlength="24" aria-label="Name">
    <div class="meters">${peaks.map((p) => `<div class="meter"><i style="height:${meterPct(p)}%"></i></div>`).join("")}</div>
    <input type="range" class="fader" min="${FADER_MIN}" max="12" step="0.5" value="${v}" aria-label="${esc(label)} level">
    <b class="val">${db(gain)}</b>
    <button class="btn small mute ${mute ? "on" : ""}">Mute</button>
    ${out ? `<button class="btn small eq-open" title="24-band graphic EQ">EQ</button>` : ""}
    <div class="learns">${learnBtn(key, "gain")}${learnBtn(key, "mute")}</div>
  </div>`;
}
const meterPct = (p) => (typeof p !== "number" ? 0 : Math.max(0, Math.min(100, ((p + 60) / 60) * 100)));

function renderMixer() {
  const cfg = C.config?.mixer;
  const m = mixerStatus();
  const root = $("#mixer-body");
  if (!cfg) {
    root.innerHTML = `<div class="card empty card-err">Connecting to the Dante Card…</div>`;
    return;
  }
  const head = `<div class="card"><h3>Mixer device <span class="tag ${cfg.enabled ? "good" : ""}">${cfg.enabled ? "on" : "off"}</span></h3>
    <p class="meta">8 stereo inputs mixed to one stereo mix (Dante device “${esc(cfg.name)}”), for when no console is connected. The mix goes to 4 stereo Dante outputs, each with its own 24-band EQ, level and mute. Route sources to its inputs and its outputs to the USB card, a Bluetooth speaker or other Dante devices.</p>
    <div class="actions"><button class="btn small ${cfg.enabled ? "" : "accent"}" id="mixer-toggle">${cfg.enabled ? "Turn off" : "Turn on"}</button>${m?.late_blocks ? `<span class="tag bad">${m.late_blocks} late blocks</span>` : ""}</div>
    ${midiCard()}</div>`;
  const sig = `${cfg.enabled}|${JSON.stringify(midiMap())}|${JSON.stringify(C.status?.devices?.mixer_midi?.learning || null)}|${JSON.stringify(C.config?.mixer_presets || [])}`;
  if (!root.querySelector(".strips") || root.dataset.sig !== sig) {
    root.dataset.sig = sig;
    const src = m || cfg;
    const strips = (src.inputs || []).map((x, i) => strip(i + 1, cfg.inputs[i]?.label || `Input ${i + 1}`, x.gain_db, x.mute, x.peak_db || [null, null]));
    strips.push(strip("master", "Master", src.master_db, src.master_mute, m?.out_peak_db || [null, null]));
    const outs = (src.outputs || []).map((x, o) => strip(`out${o + 1}`, cfg.outputs?.[o]?.label || `Out ${o + 1}`, x.gain_db, x.mute, x.peak_db || [null, null]));
    root.innerHTML =
      head +
      (cfg.enabled ? `<div class="strips">${strips.join("")}</div><h3 class="strips-head">Outputs <span class="muted">(Dante channels ${outs.map((_, o) => `${2 * o + 1}-${2 * o + 2}`).join(", ")})</span></h3><div class="strips">${outs.join("")}</div>` : "") +
      mixPresetsCard();
    return;
  }
  const card = root.querySelector(".card");
  if (card.dataset.html !== head) {
    card.outerHTML = head;
    root.querySelector(".card").dataset.html = head;
  }
  if (m) updateStrips(root, m);
}

// Levels from other clients (MIDI, OSC) and meters, without rebuilding the strips.
function updateStrips(root, m) {
  root.querySelectorAll(".strip").forEach((el) => {
    const k = el.dataset.input;
    const x = stripStatus(m, k);
    if (!x) return;
    const fader = el.querySelector(".fader");
    if (document.activeElement !== fader && Date.now() - (+el.dataset.moved || 0) > 1500) {
      fader.value = x.gain_db <= -89.5 ? FADER_MIN : Math.max(FADER_MIN, x.gain_db);
      el.querySelector(".val").textContent = db(x.gain_db);
      el.querySelector(".mute").classList.toggle("on", x.mute);
    }
    el.querySelector(".eq-open")?.classList.toggle("on", eqActive(x.eq));
    el.querySelectorAll(".meter i").forEach((bar, i) => (bar.style.height = meterPct(x.peak_db?.[i]) + "%"));
  });
}

// ---- Output EQ (24 bands, in a sheet) ------------------------------------------------------

const EQ_MAX = 12;
const eqActive = (eq) => !!eq?.on && (eq.bands || []).some((g) => g !== 0);
const hz = (f) => (f < 1000 ? `${Math.round(f)}` : `${(f / 1000).toFixed(f < 10000 ? 1 : 0)}k`);
const eqDb = (g) => `${g > 0 ? "+" : ""}${g.toFixed(1)}`;

function openEq(o) {
  const m = mixerStatus();
  const eq = m?.outputs?.[o - 1]?.eq;
  if (!eq) return toast("The mixer does not answer", true);
  const label = C.config?.mixer?.outputs?.[o - 1]?.label || `Out ${o}`;
  const bands = (m.eq_freqs || []).map((f, b) => `<div class="eq-band">
      <b class="v">${eqDb(eq.bands[b] ?? 0)}</b>
      <input type="range" class="eq-fader" min="${-EQ_MAX}" max="${EQ_MAX}" step="0.5" value="${eq.bands[b] ?? 0}" data-band="${b + 1}" aria-label="${hz(f)} Hz">
      <span>${hz(f)}</span></div>`).join("");
  openSheet(`EQ: ${label}`, `<div class="eq" data-out="${o}">
    <div class="actions"><button class="btn small eq-on ${eq.on ? "on" : ""}">${eq.on ? "EQ on" : "EQ off"}</button><button class="btn small eq-flat">Flat</button>
    <span class="muted">±${EQ_MAX} dB · double-click a band for 0</span></div>
    <div class="eq-bands">${bands}</div></div>`);
}

// Changes from other clients while the sheet is open.
function updateEqSheet(m) {
  const root = sheet.open && sheet.querySelector(".eq");
  if (!root || Date.now() - (+root.dataset.moved || 0) < 1500) return;
  const eq = m.outputs?.[root.dataset.out - 1]?.eq;
  if (!eq) return;
  root.querySelectorAll(".eq-fader").forEach((f) => {
    const g = eq.bands[f.dataset.band - 1] ?? 0;
    if (document.activeElement !== f) {
      f.value = g;
      f.previousElementSibling.textContent = eqDb(g);
    }
  });
  const on = root.querySelector(".eq-on");
  on.classList.toggle("on", eq.on);
  on.textContent = eq.on ? "EQ on" : "EQ off";
}

const sendEq = (() => {
  const timers = {};
  const pending = {};
  return (output, band, gain) => {
    const key = `${output}/${band}`;
    pending[key] = gain;
    if (timers[key]) return;
    const flush = () => {
      if (pending[key] === undefined) { timers[key] = null; return; }
      const g = pending[key];
      delete pending[key];
      agent("mixer_eq", { output, band, gain_db: g }).catch((e) => toast(e.message, true));
      timers[key] = setTimeout(flush, 60);
    };
    flush();
  };
})();

sheet.addEventListener("input", (e) => {
  if (!e.target.classList.contains("eq-fader")) return;
  const root = e.target.closest(".eq");
  root.dataset.moved = Date.now();
  e.target.previousElementSibling.textContent = eqDb(+e.target.value);
  sendEq(+root.dataset.out, +e.target.dataset.band, +e.target.value);
});
sheet.addEventListener("dblclick", (e) => {
  if (!e.target.classList.contains("eq-fader")) return;
  e.target.value = 0;
  e.target.dispatchEvent(new Event("input", { bubbles: true }));
});
sheet.addEventListener("click", (e) => {
  const root = e.target.closest(".eq");
  if (!root) return;
  const output = +root.dataset.out;
  root.dataset.moved = Date.now();
  if (e.target.classList.contains("eq-on")) {
    const on = !e.target.classList.contains("on");
    e.target.classList.toggle("on", on);
    e.target.textContent = on ? "EQ on" : "EQ off";
    agent("mixer_eq", { output, on }).catch((ex) => toast(ex.message, true));
  } else if (e.target.classList.contains("eq-flat")) {
    if (!confirm("Set all 24 bands to 0 dB?")) return;
    root.querySelectorAll(".eq-fader").forEach((f) => {
      f.value = 0;
      f.previousElementSibling.textContent = eqDb(0);
    });
    agent("mixer_eq", { output, bands: Array(root.querySelectorAll(".eq-fader").length).fill(0) }).catch((ex) => toast(ex.message, true));
  }
});

const sendLevel = (() => {
  const last = {};
  const pending = {};
  return (key, gain) => {
    pending[key] = gain;
    if (last[key]) return;
    const flush = () => {
      if (pending[key] === undefined) { last[key] = null; return; }
      const g = pending[key];
      delete pending[key];
      agent("mixer", { ...targetArgs(key), gain_db: g }).catch((e) => toast(e.message, true));
      last[key] = setTimeout(flush, 60);
    };
    flush();
  };
})();

$("#mixer-body").addEventListener("input", (e) => {
  if (!e.target.classList.contains("fader")) return;
  const el = e.target.closest(".strip");
  const v = +e.target.value;
  const gain = v <= FADER_MIN ? -90 : v;
  el.dataset.moved = Date.now();
  el.querySelector(".val").textContent = db(gain);
  sendLevel(el.dataset.input, gain);
});
$("#mixer-body").addEventListener("dblclick", (e) => {
  if (!e.target.classList.contains("fader")) return;
  e.target.value = 0;
  e.target.dispatchEvent(new Event("input", { bubbles: true }));
});
function mixPresetsCard() {
  const list = C.config?.mixer_presets || [];
  return `<div class="card"><h3>Mix presets</h3>
    <p class="meta">Saved levels and mutes of all 8 inputs, the master and the 4 outputs, and the output EQs. Recall from here, from OSC (/dc/mixpreset/recall) or with a learned MIDI button.</p>
    <form class="row" id="mixpreset-save"><input name="name" placeholder="Preset name, e.g. Background music" maxlength="64" required><button class="btn small accent">Save current levels</button></form>
    <div class="bt-list">${list.map((p, i) => `<div class="bt-row"><span><b>${i + 1}. ${esc(p.name)}</b></span><span class="actions">
      <button class="btn small accent" data-mixpreset="${esc(p.name)}" data-op="recall">Recall</button>
      ${learnBtn("", "mix_preset", p.name)}
      <button class="btn small" data-mixpreset="${esc(p.name)}" data-op="save">Update</button>
      <button class="btn small danger-ghost" data-mixpreset="${esc(p.name)}" data-op="delete">Delete</button></span></div>`).join("") || '<p class="muted">No mix presets yet.</p>'}</div></div>`;
}

$("#mixer-body").addEventListener("submit", (e) => {
  if (e.target.id !== "mixpreset-save") return;
  e.preventDefault();
  const name = e.target.name.value.trim();
  if (!name) return;
  cardAct(() => agent("mix_preset_save", { name }), `Saved ${name}`);
});

// Routing presets page: MIDI buttons.
$("#preset-list").addEventListener("click", (e) => {
  const lb = e.target.closest("[data-learn]");
  if (lb) learnClick(lb);
});

function midiCard() {
  const mm = C.status?.devices?.mixer_midi;
  const on = C.config?.mixer_midi?.enabled !== false;
  if (!mm) return "";
  const learning = mm.learning;
  const n = (mm.map || []).length;
  return `<div class="midi-line">
    <b>MIDI controller</b> ${!on ? '<span class="tag">off</span>' : mm.device ? `<span class="tag good">${esc(mm.name)}</span>` : `<span class="tag bad">${esc(mm.error || "not found")}</span>`}
    ${learning ? `<span class="tag pending-tag">${learningText(learning)}</span> <button class="btn link" id="learn-cancel">Cancel</button>` : mm.learned ? `<span class="muted">Learned ${esc(mm.learned)}</span>` : ""}
    <span class="muted">${n} control${n === 1 ? "" : "s"} mapped${mm.last ? ` · last: ${esc(mm.last)}` : ""}</span>
    <span class="actions">
      <button class="btn small" id="midi-toggle">${on ? "Turn MIDI off" : "Turn MIDI on"}</button>
      ${n ? '<button class="btn small danger-ghost" id="midi-clear">Clear MIDI map</button>' : ""}
    </span>
    <label class="row fader-top">Fader top <select id="fader-top">${[10, 6, 5, 3, 0, -5, -10]
      .map((v) => `<option value="${v}" ${v === (C.config?.mixer_midi?.fader_top_db ?? 10) ? "selected" : ""}>${v > 0 ? "+" : ""}${v} dB</option>`).join("")}</select></label>
    <p class="meta">Click “MIDI fader” or “MIDI mute” under a strip, then move the control. A fader takes over when it reaches the current level. Fader top is the level with a MIDI fader all the way up.</p>
  </div>`;
}

$("#mixer-body").addEventListener("click", (e) => {
  if (e.target.id === "mixer-toggle") return patch({ mixer: { enabled: !C.config.mixer.enabled } }, "Mixer changed");
  if (e.target.id === "midi-toggle") return patch({ mixer_midi: { enabled: C.config?.mixer_midi?.enabled === false } }, "MIDI changed");
  if (e.target.id === "midi-clear") return confirm("Clear every MIDI mapping?") && patch({ mixer_midi: { map: [] } }, "MIDI map cleared");
  if (e.target.id === "learn-cancel") return cardAct(() => agent("mixer_learn", {}));
  const lb = e.target.closest("[data-learn]");
  if (lb) return learnClick(lb);
  const mp = e.target.closest("[data-mixpreset]");
  if (mp) {
    const name = mp.dataset.mixpreset;
    if (mp.dataset.op === "recall") return cardAct(() => agent("mix_preset_recall", { name }), `Recalled ${name}`);
    if (mp.dataset.op === "save") return confirm(`Replace “${name}” with the current levels?`) && cardAct(() => agent("mix_preset_save", { name }), "Saved");
    if (mp.dataset.op === "delete") return confirm(`Delete mix preset “${name}”?`) && cardAct(() => agent("mix_preset_delete", { name }), "Deleted");
  }
  const eqb = e.target.closest(".eq-open");
  if (eqb) return openEq(+eqb.closest(".strip").dataset.input.slice(3));
  const b = e.target.closest(".mute");
  if (!b) return;
  const el = b.closest(".strip");
  const on = !b.classList.contains("on");
  b.classList.toggle("on", on);
  el.dataset.moved = Date.now();
  const k = el.dataset.input;
  agent("mixer", { ...targetArgs(k), mute: on }).catch((ex) => toast(ex.message, true));
});
$("#mixer-body").addEventListener("change", (e) => {
  if (e.target.id === "fader-top") return patch({ mixer_midi: { fader_top_db: +e.target.value } }, "Fader top changed");
  if (!e.target.classList.contains("label")) return;
  const k = e.target.closest(".strip").dataset.input;
  const list = k.startsWith("out") ? "outputs" : "inputs";
  const i = +(list === "outputs" ? k.slice(3) : k) - 1;
  const m = mixerStatus();
  const faders = (C.config.mixer[list] || []).map((x, n) => ({
    ...x,
    gain_db: m?.[list]?.[n]?.gain_db ?? x.gain_db,
    mute: m?.[list]?.[n]?.mute ?? x.mute,
    label: n === i ? e.target.value.trim() : x.label,
  }));
  patch({ mixer: { [list]: faders } }, "Renamed");
});

// ---- Sources -----------------------------------------------------------------------------

// A settings form: fields carry data-k="section.key"; Save sends only that form's fields.
function field(k, label, type = "text", extra = "") {
  const v = get(C.config, k);
  if (type === "checkbox") return `<label class="check"><input type="checkbox" data-k="${k}" ${v ? "checked" : ""}> ${label}</label>`;
  return `<label>${label}<input type="${type}" data-k="${k}" value="${esc(v ?? "")}" ${extra}></label>`;
}

function form(id, title, intro, fields, after = "") {
  return `<div class="card"><h3>${title}</h3>${intro ? `<p class="meta">${intro}</p>` : ""}
    <form class="settings" data-form="${id}">${fields.join("")}<div class="actions"><button class="btn small accent">Save</button></div></form>${after}</div>`;
}

function renderSources() {
  const root = $("#sources-body");
  if (!C.config) {
    root.innerHTML = `<div class="card empty card-err">Connecting to the Dante Card…</div>`;
    return;
  }
  renderBluetooth();
  if (root.dataset.built && (C.editing || root.contains(document.activeElement))) return;
  if (root.dataset.built === JSON.stringify(C.config) + C.status?.spotify_key_set) return;
  root.dataset.built = JSON.stringify(C.config) + C.status?.spotify_key_set;
  const keySet = C.status?.spotify_key_set;
  root.innerHTML = `<div class="cards">
    ${form("usb", "USB audio card", "A USB sound card plugged into the Pi, as its own Dante device.", [
      field("usb_audio.enabled", "On", "checkbox"),
      field("usb_audio.name", "Dante name", "text", 'maxlength="31"'),
      field("usb_audio.device", "Card (“auto” = first one that is not the console)"),
      field("usb_audio.channels", "Channels each way", "number", 'min="1" max="8"'),
    ])}
    ${form("spotify", "Spotify", "Spotify Connect (Soloist) as a 2-channel Dante device.", [
      field("spotify.enabled", "On", "checkbox"),
      field("spotify.name", "Dante name", "text", 'maxlength="31"'),
      field("spotify.connect_name", "Name in the Spotify app"),
    ], `<form class="row key" id="spotify-key"><input type="password" name="key" placeholder="${keySet ? "API key is set (type to replace)" : "Soloist API key"}" autocomplete="off"><button class="btn small">Save key</button></form>`)}
    ${form("bluetooth", "Bluetooth", "Phones play into Dante; speakers play from Dante. Each is its own Dante device.", [
      field("bluetooth.enabled", "On", "checkbox"),
      field("bluetooth.alias", "Name phones see"),
    ], `<div id="bt-body"></div>`)}
    ${form("midi", "Network MIDI", "The console's MIDI port as an RTP-MIDI (AppleMIDI) session.", [
      field("midi.enabled", "On", "checkbox"),
      field("midi.name", "Session name"),
      field("midi.port", "UDP port", "number", 'min="1024" max="65534"'),
      field("midi.device", "MIDI device"),
    ], midiStatus())}
    ${form("console", "Console", "The X32 Dante device. A change here restarts console audio.", [
      field("bridge.name", "Dante name", "text", 'maxlength="31"'),
      field("bridge.channels", "Channels each way", "number", 'min="2" max="32" step="2"'),
      field("audio.latency_us", "Dante latency (µs)", "number", 'min="250" max="10000" step="250"'),
      field("clock.hold_s", "Auto clock: wait before changing (s)", "number", 'min="0" max="300"'),
      field("network.interface", "Network interface"),
    ])}
  </div>`;
  renderBluetooth();
}

function midiStatus() {
  const m = C.status?.midi;
  if (!m || typeof m !== "object") return "";
  const rows = Object.entries(m).filter(([k, v]) => k !== "updated_ms" && (typeof v !== "object" || v === null || Array.isArray(v)));
  return `<div class="kv">${rows.map(([k, v]) => `<span>${esc(k.replace(/_/g, " "))}</span><b>${esc(Array.isArray(v) ? v.length : v)}</b>`).join("")}</div>`;
}

$("#sources-body").addEventListener("submit", (e) => {
  e.preventDefault();
  if (e.target.id === "spotify-key") {
    const key = e.target.key.value.trim();
    if (!key) return;
    e.target.reset();
    return cardAct(() => agent("spotify_key", { key }), "Key saved");
  }
  const p = {};
  e.target.querySelectorAll("[data-k]").forEach((el) => {
    const [sec, key] = el.dataset.k.split(".");
    let v = el.type === "checkbox" ? el.checked : el.type === "number" ? +el.value : el.value.trim();
    if (key === "interface" && v === "") v = null;
    (p[sec] ||= {})[key] = v;
  });
  if (e.target.dataset.form === "console" && !confirm("Save? Console audio restarts.")) return;
  document.activeElement?.blur();
  $("#sources-body").dataset.built = "";
  patch(p);
});

function renderBluetooth() {
  const el = $("#bt-body");
  const bt = C.bt;
  if (!el || !bt) return;
  if (el.contains(document.activeElement)) return;
  if (bt.error && !bt.devices) {
    el.innerHTML = `<p class="muted">${esc(bt.error)}</p>`;
    return;
  }
  const pairing = bt.pairing_s > 0;
  el.innerHTML = `<div class="actions">
      <button class="btn small ${pairing ? "" : "accent"}" data-bt="pairable" data-s="${pairing ? 0 : 120}">${pairing ? `Stop pairing (${bt.pairing_s} s)` : "Pair a device…"}</button>
      ${bt.available ? "" : '<span class="tag bad">no Bluetooth adapter</span>'}${bt.error ? `<span class="tag bad">${esc(bt.error)}</span>` : ""}
    </div>
    ${bt.message ? `<p class="meta">${esc(bt.message)}</p>` : ""}
    ${pairing ? `<p class="meta">Phones: pair with “${esc(bt.alias || "")}” now. Speakers: put them in pairing mode, then pick them here.</p>
      <div class="bt-list">${(bt.nearby || []).map((n) => `<div class="bt-row"><span>${esc(n.label || n.address)} <span class="muted">${n.rssi ?? ""}</span></span><button class="btn small" data-bt="pair" data-a="${esc(n.address)}">Pair</button></div>`).join("") || '<p class="muted">Looking for speakers…</p>'}</div>` : ""}
    <div class="bt-list">${(bt.devices || []).map((d) => `<div class="bt-row">
      <span><b>${esc(d.label || d.address)}</b> <span class="tag">${d.kind === "phone" ? "phone → Dante" : "Dante → speaker"}</span> ${d.connected ? '<span class="tag good">connected</span>' : ""}<br>
        <span class="meta">Dante “${esc(d.name)}” · ${db(d.level_db)} dB</span></span>
      <span class="actions">
        <button class="btn small" data-bt="${d.connected ? "disconnect" : "connect"}" data-a="${esc(d.address)}" ${d.busy ? "disabled" : ""}>${d.connected ? "Disconnect" : "Connect"}</button>
        <button class="btn small" data-bt="edit" data-a="${esc(d.address)}">Edit</button>
        <button class="btn small danger-ghost" data-bt="forget" data-a="${esc(d.address)}">Forget</button>
      </span></div>`).join("") || '<p class="muted">No paired devices.</p>'}</div>`;
}

$("#sources-body").addEventListener("click", (e) => {
  const b = e.target.closest("[data-bt]");
  if (!b) return;
  e.preventDefault();
  const address = b.dataset.a;
  const op = b.dataset.bt;
  if (op === "pairable") return cardAct(() => agent("bt_pairable", { seconds: +b.dataset.s }));
  if (op === "forget" && !confirm("Forget this device? Pair it again to use it.")) return;
  if (op === "edit") {
    const d = C.bt.devices.find((x) => x.address === address);
    openSheet(`Bluetooth: ${d.label || address}`, `<form id="bt-edit">
      <label>Dante name<input name="name" value="${esc(d.name)}" maxlength="31" required></label>
      <label>Level (dB)<input name="level" type="number" step="0.5" min="-90" max="12" value="${d.level_db}"></label>
      <div class="actions"><button class="btn accent">Save</button></div></form>`);
    $("#bt-edit").addEventListener("submit", (ev) => {
      ev.preventDefault();
      sheet.close();
      cardAct(() => agent("bt_update", { address, name: ev.target.name.value.trim(), level_db: +ev.target.level.value }), "Saved");
    });
    return;
  }
  cardAct(() => agent(`bt_${op}`, { address }));
});

window.addEventListener("cardview", () => cardPoll());
