"use strict";

// ---- state -------------------------------------------------------------------------------

const S = {
  devices: [],
  version: 0,
  presets: [],
  info: null,
  view: null,
  patchDevice: null,
  connected: false,
  filter: "",
};

const store = {
  get(key, fallback) {
    try { const v = localStorage.getItem(key); return v === null ? fallback : JSON.parse(v); } catch { return fallback; }
  },
  set(key, value) {
    try { localStorage.setItem(key, JSON.stringify(value)); } catch { /* private mode */ }
  },
};

const foldedTx = new Set(store.get("foldedTx", []));
const foldedRx = new Set(store.get("foldedRx", []));

const $ = (sel, root = document) => root.querySelector(sel);
const esc = (s) => String(s ?? "").replace(/[&<>"']/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" }[c]));
const pad = (n) => String(n).padStart(2, "0");

// ---- server ------------------------------------------------------------------------------

async function api(path, body) {
  const opts = body === undefined ? {} : {
    method: "POST",
    headers: { "Content-Type": "application/json", "X-Dante-Card": "1" },
    body: JSON.stringify(body),
  };
  const r = await fetch(path, opts);
  const data = await r.json().catch(() => ({}));
  if (r.status === 401 && path !== "/api/login") {
    showLogin();
    throw new Error("Log in first");
  }
  if (!r.ok) throw new Error(data.error || `${r.status} ${r.statusText}`);
  return data;
}

function showLogin() {
  clearTimeout(pollTimer);
  $("#login").hidden = false;
  $("#login-form").password.focus();
}

$("#login-form").addEventListener("submit", async (e) => {
  e.preventDefault();
  const err = $("#login-error");
  err.hidden = true;
  try {
    await api("/api/login", { password: e.target.password.value });
    e.target.reset();
    $("#login").hidden = true;
    start();
  } catch (ex) {
    err.textContent = ex.message;
    err.hidden = false;
  }
});

function report(result, okMessage) {
  if (result.errors && result.errors.length) {
    result.errors.forEach((e) => toast(e, true));
  } else if (okMessage) {
    toast(okMessage);
  }
}

function toast(text, error = false) {
  const el = document.createElement("div");
  el.className = "toast" + (error ? " error" : "");
  el.textContent = text;
  $("#toasts").append(el);
  setTimeout(() => el.remove(), error ? 7000 : 2500);
}

async function act(fn, okMessage) {
  try {
    report(await fn(), okMessage);
  } catch (e) {
    toast(e.message, true);
  }
  // Now, and once more when the device has taken the change.
  poll().then(() => {
    clearTimeout(pollTimer);
    pollTimer = setTimeout(poll, 400);
  });
}

let pollTimer = null;
async function poll() {
  clearTimeout(pollTimer);
  try {
    const data = await api(`/api/state?since=${S.version}`);
    if (!data.unchanged) {
      S.devices = data.devices;
      S.version = data.version;
      render();
    }
    setConnected(true);
  } catch (e) {
    if (!$("#login").hidden) return; // logged out: stop polling until login
    setConnected(false);
  }
  pollTimer = setTimeout(poll, document.hidden ? 10000 : 1500);
}

function setConnected(ok) {
  if (ok === S.connected) return;
  S.connected = ok;
  const c = $("#conn");
  c.className = "conn " + (ok ? "ok" : "down");
  c.title = ok ? "Connected to server" : "Server unreachable";
  if (!ok) toast("Lost connection to the server", true);
}

document.addEventListener("visibilitychange", () => { if (!document.hidden) poll(); });

// ---- helpers -----------------------------------------------------------------------------

const device = (name) => S.devices.find((d) => d.name === name);

// Dante reports a device's own transmitters as "." in some replies.
const sourceDevice = (rxDev, ch) => (ch.tx_device === "." ? rxDev.name : ch.tx_device);

function txLabel(devName, chName) {
  return `${devName} · ${chName}`;
}

function stateTitle(ch) {
  return { ok: "Connected", pending: "Connecting / unresolved", error: `Error (status 0x${ch.status.toString(16)})`, none: "Not routed" }[ch.state] || ch.state;
}

function subscribe(routes) {
  return act(() => api("/api/subscribe", { routes }));
}

function unsubscribe(channels) {
  return act(() => api("/api/unsubscribe", { channels }));
}

function matches(filter, ...texts) {
  if (!filter) return true;
  return texts.some((t) => String(t).toLowerCase().includes(filter));
}

// ---- views -------------------------------------------------------------------------------

function setView(view) {
  S.view = view;
  store.set("view", view);
  document.querySelectorAll("#tabs button").forEach((b) => b.classList.toggle("active", b.dataset.view === view));
  document.querySelectorAll(".view").forEach((v) => v.classList.toggle("active", v.id === `view-${view}`));
  window.dispatchEvent(new Event("cardview"));
  render();
}

$("#tabs").addEventListener("click", (e) => {
  const b = e.target.closest("button[data-view]");
  if (b) setView(b.dataset.view);
});

function render() {
  if (S.view === "matrix") renderMatrix();
  else if (S.view === "patch") renderPatch();
  else if (S.view === "devices") renderDevices();
  else if (S.view === "presets") renderPresets();
  else if (typeof CARD_VIEWS !== "undefined" && CARD_VIEWS[S.view]) CARD_VIEWS[S.view]();
}

// Matrix: TX channels as columns, RX channels as rows, like Dante Controller.
function renderMatrix() {
  const table = $("#matrix");
  const f = S.filter;
  const txDevs = S.devices.filter((d) => d.tx.length && (matches(f, d.name) || d.tx.some((c) => matches(f, c.name))));
  const rxDevs = S.devices.filter((d) => d.rx.length && (matches(f, d.name) || d.rx.some((c) => matches(f, c.name))));
  if (!S.devices.length) {
    table.innerHTML = `<tbody><tr><td class="empty">${S.connected ? "Looking for Dante devices…" : "Connecting to the server…"}</td></tr></tbody>`;
    return;
  }
  const txCols = (d) => (foldedTx.has(d.name) ? [null] : d.tx.filter((c) => matches(f, d.name, c.name)));

  let h1 = `<tr><th class="corner" rowspan="2">RX ↓ &nbsp; TX →</th>`;
  let h2 = "<tr>";
  for (const d of txDevs) {
    const cols = txCols(d);
    const folded = foldedTx.has(d.name);
    h1 += `<th class="txdev ${folded ? "folded" : ""} ${d.online ? "" : "offline"}" colspan="${cols.length}" data-fold-tx="${esc(d.name)}" title="${esc(d.name)} — click to ${folded ? "unfold" : "fold"}">${folded ? "▸" : "▾"} ${esc(d.name)}</th>`;
    cols.forEach((c, i) => {
      h2 += c
        ? `<th class="txch ${i === 0 ? "first" : ""}" title="${esc(txLabel(d.name, c.name))}"><span>${pad(c.id)} ${esc(c.name)}</span></th>`
        : `<th class="txch first"><span>${d.tx.length} ch</span></th>`;
    });
  }
  h1 += "</tr>";
  h2 += "</tr>";

  let body = "";
  const totalCols = txDevs.reduce((n, d) => n + txCols(d).length, 0);
  for (const r of rxDevs) {
    const folded = foldedRx.has(r.name);
    const routed = r.rx.filter((c) => c.tx_channel).length;
    body += `<tr class="rxdev ${r.online ? "" : "offline"}"><th data-fold-rx="${esc(r.name)}">${folded ? "▸" : "▾"} ${esc(r.name)}
      <span class="count">${routed}/${r.rx.length}</span>${r.online ? "" : '<span class="tag bad">offline</span>'}</th>`;
    if (folded) {
      for (const d of txDevs) {
        txCols(d).forEach((c, i) => {
          const n = r.rx.filter((ch) => sourceDevice(r, ch) === d.name && (!c || ch.tx_channel === c.name)).length;
          body += `<td class="x ${i === 0 ? "first" : ""}">${n ? `<span class="count">${n}</span>` : ""}</td>`;
        });
      }
      body += "</tr>";
      continue;
    }
    body += `<td colspan="${totalCols}"></td></tr>`;
    for (const ch of r.rx.filter((c) => matches(f, r.name, c.name) || !f)) {
      const src = ch.tx_channel ? txLabel(sourceDevice(r, ch), ch.tx_channel) : "";
      body += `<tr class="${r.online ? "" : "offline"}"><th title="${esc(r.name)} ${pad(ch.id)} ${esc(ch.name)}${src ? " ← " + esc(src) : ""}"><span class="chid">${pad(ch.id)}</span>${esc(ch.name)}${src ? `<span class="src">← ${esc(src)}</span>` : ""}</th>`;
      for (const d of txDevs) {
        txCols(d).forEach((c, i) => {
          const first = i === 0 ? "first" : "";
          if (!c) {
            const on = sourceDevice(r, ch) === d.name && ch.tx_channel;
            body += `<td class="x ${first}" title="${esc(d.name)} (folded)">${on ? `<span class="dot ${ch.state}"></span>` : ""}</td>`;
            return;
          }
          const on = ch.tx_channel === c.name && sourceDevice(r, ch) === d.name;
          body += `<td class="x ${first}" data-rx="${esc(r.name)}" data-rc="${ch.id}" data-tx="${esc(d.name)}" data-tc="${esc(c.name)}" data-on="${on ? 1 : 0}" title="${esc(txLabel(d.name, c.name))} → ${esc(r.name)} ${pad(ch.id)} ${esc(ch.name)}${on ? " — " + stateTitle(ch) : ""}">${on ? `<span class="dot ${ch.state}"></span>` : ""}</td>`;
        });
      }
      body += "</tr>";
    }
  }
  if (!txDevs.length && !rxDevs.length) body = `<tr><td class="empty">Nothing matches the filter.</td></tr>`;
  table.innerHTML = `<thead>${h1}${h2}</thead><tbody>${body}</tbody>`;
}

$("#matrix").addEventListener("click", (e) => {
  const fx = e.target.closest("[data-fold-tx]");
  if (fx) return toggleFold(foldedTx, "foldedTx", fx.dataset.foldTx);
  const fr = e.target.closest("[data-fold-rx]");
  if (fr) return toggleFold(foldedRx, "foldedRx", fr.dataset.foldRx);
  const cell = e.target.closest("td[data-rx]");
  if (!cell) return;
  const { rx, rc, tx, tc, on } = cell.dataset;
  cell.innerHTML = on === "1" ? "" : '<span class="dot pending"></span>';
  if (on === "1") unsubscribe([{ rx_device: rx, rx_channel: +rc }]);
  else subscribe([{ rx_device: rx, rx_channel: +rc, tx_device: tx, tx_channel: tc }]);
});

function toggleFold(set, key, name) {
  set.has(name) ? set.delete(name) : set.add(name);
  store.set(key, [...set]);
  renderMatrix();
}

$("#matrix-filter").addEventListener("input", (e) => {
  S.filter = e.target.value.trim().toLowerCase();
  renderMatrix();
});

// Patch: one receiving device at a time, phone friendly.
function renderPatch() {
  const rxDevs = S.devices.filter((d) => d.rx.length);
  if (!device(S.patchDevice) && rxDevs.length) S.patchDevice = rxDevs[0].name;
  $("#patch-devices").innerHTML = rxDevs
    .map((d) => `<button class="chip ${d.name === S.patchDevice ? "active" : ""} ${d.online ? "" : "offline"}" data-dev="${esc(d.name)}">${esc(d.name)}</button>`)
    .join("");
  const d = device(S.patchDevice);
  $("#patch-range").disabled = $("#patch-clear").disabled = !d;
  if (!d) {
    $("#patch-list").innerHTML = `<li class="empty">${S.connected ? "No receiving devices found yet." : "Connecting…"}</li>`;
    return;
  }
  $("#patch-list").innerHTML = d.rx
    .map((ch) => {
      const from = ch.tx_channel
        ? `<span class="dot ${ch.state}" title="${esc(stateTitle(ch))}"></span> <b>${esc(ch.tx_channel)}</b> @ ${esc(sourceDevice(d, ch))}`
        : `<span class="muted">—</span>`;
      return `<li class="rx-item" data-rc="${ch.id}"><span class="num">${pad(ch.id)}</span><span class="name">${esc(ch.name)}</span><span class="from">${from}</span></li>`;
    })
    .join("");
}

$("#patch-devices").addEventListener("click", (e) => {
  const b = e.target.closest("[data-dev]");
  if (!b) return;
  S.patchDevice = b.dataset.dev;
  store.set("patchDevice", S.patchDevice);
  renderPatch();
});

$("#patch-list").addEventListener("click", (e) => {
  const li = e.target.closest("[data-rc]");
  if (li) openPicker(S.patchDevice, +li.dataset.rc);
});

$("#patch-clear").addEventListener("click", () => {
  const d = device(S.patchDevice);
  if (!d) return;
  const routed = d.rx.filter((c) => c.tx_channel);
  if (!routed.length) return toast("Nothing is routed to this device");
  if (!confirm(`Clear all ${routed.length} routes into ${d.name}?`)) return;
  unsubscribe(routed.map((c) => ({ rx_device: d.name, rx_channel: c.id })));
});

const sheet = $("#sheet");
function openSheet(title, html) {
  sheet.innerHTML = `<div class="head"><h3>${esc(title)}</h3><button class="btn small" data-close>Close</button></div><div class="body">${html}</div>`;
  if (!sheet.open) sheet.showModal();
}
sheet.addEventListener("click", (e) => {
  if (e.target === sheet || e.target.closest("[data-close]")) sheet.close();
});

function openPicker(rxName, rxId) {
  const r = device(rxName);
  const ch = r && r.rx.find((c) => c.id === rxId);
  if (!ch) return;
  const current = ch.tx_channel ? [sourceDevice(r, ch), ch.tx_channel] : null;
  const devs = S.devices.filter((d) => d.tx.length);
  const html = `
    <input type="search" id="picker-filter" placeholder="Search transmit channels" autocomplete="off">
    <button class="btn" data-clear ${current ? "" : "disabled"}>No source (clear)</button>
    ${devs
      .map(
        (d) => `<details class="picker-dev" ${current && current[0] === d.name ? "open" : devs.length === 1 ? "open" : ""}>
        <summary>${esc(d.name)} <span class="count">${d.tx.length} ch</span>${d.online ? "" : '<span class="tag bad">offline</span>'}</summary>
        <div class="picker-grid">${d.tx
          .map((c) => `<button data-tx="${esc(d.name)}" data-tc="${esc(c.name)}" class="${current && current[0] === d.name && current[1] === c.name ? "current" : ""}"><span class="num">${pad(c.id)}</span>${esc(c.name)}</button>`)
          .join("")}</div></details>`
      )
      .join("") || '<p class="muted">No transmitting devices found.</p>'}`;
  openSheet(`${r.name} ${pad(ch.id)} ${ch.name} ← source`, html);
  const body = $(".body", sheet);
  body.addEventListener("click", (e) => {
    const b = e.target.closest("button[data-tx], button[data-clear]");
    if (!b) return;
    sheet.close();
    if (b.dataset.clear !== undefined) unsubscribe([{ rx_device: r.name, rx_channel: ch.id }]);
    else subscribe([{ rx_device: r.name, rx_channel: ch.id, tx_device: b.dataset.tx, tx_channel: b.dataset.tc }]);
  });
  $("#picker-filter", sheet).addEventListener("input", (e) => {
    const q = e.target.value.trim().toLowerCase();
    sheet.querySelectorAll(".picker-dev").forEach((det) => {
      let any = false;
      det.querySelectorAll("button[data-tc]").forEach((b) => {
        const show = matches(q, b.dataset.tc, b.dataset.tx);
        b.hidden = !show;
        any ||= show;
      });
      det.hidden = !any;
      if (q) det.open = true;
    });
  });
}

$("#patch-range").addEventListener("click", () => {
  const r = device(S.patchDevice);
  const txDevs = S.devices.filter((d) => d.tx.length);
  if (!r || !txDevs.length) return toast("Need a transmitting and a receiving device", true);
  openSheet(`Patch a range into ${r.name}`, `
    <label>From device<select id="pr-dev">${txDevs.map((d) => `<option>${esc(d.name)}</option>`).join("")}</select></label>
    <label>Starting at TX channel<select id="pr-tx"></select></label>
    <label>Into ${esc(r.name)} starting at RX channel<select id="pr-rx">${r.rx.map((c) => `<option value="${c.id}">${pad(c.id)} ${esc(c.name)}</option>`).join("")}</select></label>
    <label>Number of channels<input id="pr-n" type="number" min="1" value="${Math.min(r.rx.length, txDevs[0].tx.length)}"></label>
    <button class="btn accent" id="pr-go">Patch</button>`);
  const fillTx = () => {
    const d = device($("#pr-dev").value);
    $("#pr-tx").innerHTML = d.tx.map((c, i) => `<option value="${i}">${pad(c.id)} ${esc(c.name)}</option>`).join("");
  };
  $("#pr-dev").addEventListener("change", fillTx);
  fillTx();
  $("#pr-go").addEventListener("click", () => {
    const d = device($("#pr-dev").value);
    const txStart = +$("#pr-tx").value;
    const rxStart = r.rx.findIndex((c) => c.id === +$("#pr-rx").value);
    const n = Math.max(1, +$("#pr-n").value || 1);
    const routes = [];
    for (let i = 0; i < n && txStart + i < d.tx.length && rxStart + i < r.rx.length; i++) {
      routes.push({ rx_device: r.name, rx_channel: r.rx[rxStart + i].id, tx_device: d.name, tx_channel: d.tx[txStart + i].name });
    }
    sheet.close();
    act(() => api("/api/subscribe", { routes }), `Patched ${routes.length} channels`);
  });
});

// Devices: status, renaming, manual devices, and installing the app.
function renderDevices() {
  const list = $("#device-list");
  const openNames = new Set([...list.querySelectorAll("details[open]")].map((d) => d.dataset.dev));
  if (list.contains(document.activeElement) && document.activeElement.tagName === "INPUT") return; // don't clobber typing
  list.innerHTML = S.devices.length
    ? S.devices
        .map((d) => `<div class="card ${d.online ? "" : "offline"}">
      <h3>${esc(d.name)} ${d.online ? "" : '<span class="tag bad">offline</span>'}${d.manual ? '<span class="tag">added by address</span>' : ""}</h3>
      <div class="meta">${esc(d.ip)}:${d.port}${d.manufacturer || d.model ? " · " + esc([d.manufacturer, d.model].filter(Boolean).join(" ")) : ""}${d.sample_rate ? ` · ${d.sample_rate / 1000} kHz` : ""}</div>
      <div class="meta">${d.tx.length} transmit · ${d.rx.length} receive · ${d.rx.filter((c) => c.tx_channel).length} routed in</div>
      ${d.error ? `<p class="muted">${esc(d.error)}</p>` : ""}
      <details data-dev="${esc(d.name)}" ${openNames.has(d.name) ? "open" : ""}><summary>Channel names</summary>
        ${namesEditor(d, "tx", "Transmit")}${namesEditor(d, "rx", "Receive")}
      </details>
      <div class="actions">${!d.online || d.manual ? `<button class="btn small danger-ghost" data-forget="${esc(d.name)}">Forget</button>` : ""}</div>
    </div>`)
        .join("")
    : `<div class="card empty">${S.connected ? "No Dante devices found yet. They must be on the same network segment as this server for mDNS to find them; otherwise add them by address below." : "Connecting to the server…"}</div>`;
}

function namesEditor(d, dir, label) {
  const chans = d[dir];
  if (!chans.length) return "";
  return `<p class="meta">${label} — edit and press Enter</p><div class="names">${chans
    .map((c) => `<span class="num">${pad(c.id)}</span><input value="${esc(c.name)}" maxlength="31" data-rename="${dir}" data-dev="${esc(d.name)}" data-ch="${c.id}" data-orig="${esc(c.name)}">`)
    .join("")}</div>`;
}

$("#device-list").addEventListener("keydown", (e) => {
  const input = e.target.closest("input[data-rename]");
  if (!input || e.key !== "Enter") return;
  e.preventDefault();
  const name = input.value.trim();
  if (name === input.dataset.orig) return input.blur();
  input.blur();
  act(() => api("/api/rename", { device: input.dataset.dev, direction: input.dataset.rename, channel: +input.dataset.ch, name }), `Renamed to ${name}`);
});

$("#device-list").addEventListener("focusout", () => setTimeout(() => {
  if (!$("#device-list").contains(document.activeElement)) renderDevices();
}, 0));

$("#device-list").addEventListener("click", (e) => {
  const b = e.target.closest("[data-forget]");
  if (b && confirm(`Forget ${b.dataset.forget}?`)) act(() => api("/api/devices/forget", { device: b.dataset.forget }));
});

$("#add-device").addEventListener("submit", (e) => {
  e.preventDefault();
  const address = e.target.address.value.trim();
  act(async () => {
    const r = await api("/api/devices/add", { address });
    e.target.reset();
    return { errors: [], name: r.name };
  }, `Added ${address}`);
});

// Presets: snapshots of routing to recall later.
async function loadPresets() {
  try { S.presets = await api("/api/presets"); } catch { /* shown by poll */ }
  renderPresets();
}

function renderPresets() {
  const checks = $("#preset-devices");
  const checked = new Set([...checks.querySelectorAll("input:checked")].map((i) => i.value));
  const fresh = !checks.childElementCount;
  const rxDevs = S.devices.filter((d) => d.rx.length && d.online);
  checks.innerHTML = rxDevs.length
    ? "Include: " + rxDevs.map((d) => `<label><input type="checkbox" value="${esc(d.name)}" ${fresh || checked.has(d.name) ? "checked" : ""}>${esc(d.name)}</label>`).join("")
    : "";
  $("#preset-list").innerHTML = S.presets.length
    ? S.presets
        .map((p) => `<div class="card"><h3>${esc(p.name)}</h3>
        <div class="meta">${p.routes.length} routes · ${p.devices.map(esc).join(", ")}</div>
        <div class="meta">Saved ${new Date(p.saved_at * 1000).toLocaleString()}</div>
        <div class="actions"><button class="btn accent small" data-apply="${esc(p.name)}">Recall</button>
        ${typeof learnBtn === "function" && C.status?.devices?.mixer_midi?.device ? learnBtn("", "route_preset", p.name) : ""}
        <button class="btn small danger-ghost" data-delete="${esc(p.name)}">Delete</button></div></div>`)
        .join("")
    : `<div class="card empty">No presets yet. Save the current routing above to recall it later.</div>`;
}

$("#save-preset").addEventListener("submit", (e) => {
  e.preventDefault();
  const name = e.target.name.value.trim();
  const devices = [...$("#preset-devices").querySelectorAll("input:checked")].map((i) => i.value);
  if (!devices.length) return toast("Pick at least one device", true);
  act(async () => {
    const r = await api("/api/presets/save", { name, devices });
    e.target.reset();
    await loadPresets();
    return { errors: [], ...r };
  }, `Saved “${name}”`);
});

$("#preset-list").addEventListener("click", (e) => {
  const a = e.target.closest("[data-apply]");
  const d = e.target.closest("[data-delete]");
  if (a && confirm(`Recall “${a.dataset.apply}”? Channels on its devices that aren't in the preset will be cleared.`)) {
    act(() => api("/api/presets/apply", { name: a.dataset.apply }), `Recalled “${a.dataset.apply}”`);
  }
  if (d && confirm(`Delete preset “${d.dataset.delete}”?`)) {
    act(async () => { await api("/api/presets/delete", { name: d.dataset.delete }); await loadPresets(); return {}; });
  }
});

// ---- installing ---------------------------------------------------------------------------

let installPrompt = null;
const standalone = matchMedia("(display-mode: standalone)").matches || navigator.standalone;

window.addEventListener("beforeinstallprompt", (e) => {
  e.preventDefault();
  installPrompt = e;
  $("#install").hidden = false;
});
$("#install").addEventListener("click", async () => {
  if (!installPrompt) return;
  installPrompt.prompt();
  await installPrompt.userChoice;
  installPrompt = null;
  $("#install").hidden = true;
});
window.addEventListener("appinstalled", () => toast("Installed"));

function renderAppCard() {
  let html = `<h3>Install the app</h3>`;
  if (standalone) {
    html += `<p>Running as an installed app.</p>`;
  } else if (window.isSecureContext) {
    html += `<p>Use <b>Install app</b> at the top, or your browser's menu: <b>Install app</b> / <b>Add to Home Screen</b> (Safari: Share → Add to Home Screen).</p>`;
  } else {
    html += `<p>Browsers only install web apps over HTTPS. Open this page through your HTTPS reverse proxy (nginx) to install it.</p>`;
  }
  if (S.info) {
    html += `<p class="meta">Server ${esc(S.info.hostname)} (${S.info.ips.filter((ip) => !ip.startsWith("127.")).map(esc).join(", ")}) · v${esc(S.info.version)}</p>`;
  }
  html += `<div class="actions"><button class="btn small" id="logout">Log out</button></div>`;
  $("#app-card").innerHTML = html;
  $("#logout").addEventListener("click", async () => {
    await api("/api/logout", {}).catch(() => {});
    showLogin();
  });
}

// ---- start --------------------------------------------------------------------------------

if ("serviceWorker" in navigator && window.isSecureContext) {
  navigator.serviceWorker.register("/sw.js").catch((e) => console.warn("service worker", e));
}

function start() {
  api("/api/info").then((info) => { S.info = info; renderAppCard(); }).catch(() => {});
  loadPresets();
  poll();
  if (typeof cardPoll === "function") cardPoll();
}

window.addEventListener("DOMContentLoaded", () => {
S.patchDevice = store.get("patchDevice", null);
setView(store.get("view", "card"));
renderAppCard();
api("/api/session")
  .then((s) => (s.logged_in ? start() : showLogin()))
  .catch(() => { setConnected(false); setTimeout(() => location.reload(), 5000); });
});
