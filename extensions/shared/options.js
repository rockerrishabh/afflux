"use strict";

const api = globalThis.browser || globalThis.chrome;

const els = {
  hostStatus: document.getElementById("host-status"),
  checkConnection: document.getElementById("check-connection"),
  protoVersion: document.getElementById("proto-version"),
  extVersion: document.getElementById("ext-version"),
  connDetail: document.getElementById("conn-detail"),
  connNote: document.getElementById("conn-note"),
  bypassInput: document.getElementById("bypass-input"),
  bypassSubdomains: document.getElementById("bypass-subdomains"),
  addBypassBtn: document.getElementById("add-bypass-btn"),
  bypassList: document.getElementById("bypass-rules-list"),
  bypassEmpty: document.getElementById("bypass-empty"),
  optEnabled: document.getElementById("opt-enabled"),
  optOverlay: document.getElementById("opt-overlay"),
  optAltClick: document.getElementById("opt-alt-click"),
  optMimeEnabled: document.getElementById("opt-mime-enabled"),
  optMimeList: document.getElementById("opt-mime-list"),
  optExtEnabled: document.getElementById("opt-ext-enabled"),
  optExtList: document.getElementById("opt-ext-list"),
  saveOptions: document.getElementById("save-options"),
  optionsNote: document.getElementById("options-note"),
};

const navButtons = [...document.querySelectorAll(".nav-item[data-section]")];
const panels = [...document.querySelectorAll(".section-panel")];

function showSection(name) {
  const valid = panels.some((p) => p.id === `sec-${name}`) ? name : "connection";
  for (const btn of navButtons) {
    btn.classList.toggle("active", btn.dataset.section === valid);
  }
  const target = document.getElementById(`sec-${valid}`);
  if (target && typeof target.scrollIntoView === "function") {
    target.scrollIntoView({ behavior: "smooth", block: "start" });
  }
}

for (const btn of navButtons) {
  btn.addEventListener("click", () => {
    const sec = btn.dataset.section || "connection";
    showSection(sec);
    if (globalThis.location) globalThis.location.hash = sec;
  });
}

function renderBypassRules(rules) {
  const list = Array.isArray(rules) ? [...rules].sort((a, b) => a.host.localeCompare(b.host)) : [];
  els.bypassList.replaceChildren();
  els.bypassEmpty.hidden = list.length > 0;
  for (const rule of list) {
    const li = document.createElement("li");
    const info = document.createElement("div");
    const host = document.createElement("strong");
    host.textContent = rule.host;
    const scope = document.createElement("div");
    scope.className = "muted-small";
    scope.textContent = rule.includeSubdomains !== false ? "Subdomains included" : "Host only";
    info.append(host, scope);

    const rm = document.createElement("button");
    rm.type = "button";
    rm.className = "btn-danger-ghost";
    rm.textContent = "Remove";
    rm.addEventListener("click", async () => {
      const res = await api.runtime.sendMessage({
        type: "afflux:removeBypass",
        host: rule.host,
      });
      if (res) renderBypassRules(res.bypassRules);
    });
    li.append(info, rm);
    els.bypassList.appendChild(li);
  }
}

async function checkConn(forceReconnect) {
  els.checkConnection.disabled = true;
  els.connNote.hidden = false;
  els.connNote.textContent = forceReconnect
    ? "Reconnecting to io.afflux.nmh…"
    : "Checking connection…";
  try {
    const state = forceReconnect
      ? await api.runtime.sendMessage({ type: "afflux:reconnect" })
      : await api.runtime.sendMessage({ type: "afflux:getState" });
    const connected = !!(state && state.connected);
    els.hostStatus.textContent = connected ? "Native host connected" : "Disconnected";
    els.hostStatus.className = `pill ${connected ? "connected" : "disconnected"}`;
    els.connDetail.textContent = connected ? "Connected" : "Unreachable";
    els.connNote.textContent = connected
      ? "Native messaging bridge is healthy."
      : (state && state.message) || "affluxd did not respond. Review the Onboarding checklist.";
    if (state && state.protocolVersion) els.protoVersion.textContent = `v${state.protocolVersion}`;
    if (state && state.extensionVersion) els.extVersion.textContent = `v${state.extensionVersion}`;
  } catch {
    els.hostStatus.textContent = "Disconnected";
    els.hostStatus.className = "pill disconnected";
    els.connDetail.textContent = "Unavailable";
    els.connNote.textContent = "Could not contact the extension background worker.";
  } finally {
    els.checkConnection.disabled = false;
  }
}

async function loadOptions() {
  const opts = await api.runtime.sendMessage({ type: "afflux:getOptions" });
  if (!opts) return;
  if (opts.protocolVersion) els.protoVersion.textContent = `v${opts.protocolVersion}`;
  if (opts.extensionVersion) els.extVersion.textContent = `v${opts.extensionVersion}`;
  els.optEnabled.checked = opts.enabled !== false;
  els.optOverlay.checked = opts.overlayEnabled !== false;
  els.optAltClick.checked = opts.altClickEnabled !== false;
  const rules = opts.interceptRules || {};
  els.optMimeEnabled.checked = rules.mimeEnabled !== false;
  els.optMimeList.value = (rules.mimeTypes || []).join(", ");
  els.optExtEnabled.checked = rules.extEnabled !== false;
  els.optExtList.value = (rules.extensions || []).join(", ");
  renderBypassRules(opts.bypassRules || []);
}

els.checkConnection.addEventListener("click", () => void checkConn(true));

els.addBypassBtn.addEventListener("click", async () => {
  const host = (els.bypassInput.value || "").trim();
  if (!host) return;
  const res = await api.runtime.sendMessage({
    type: "afflux:addBypass",
    host,
    includeSubdomains: els.bypassSubdomains.checked,
  });
  els.bypassInput.value = "";
  if (res) renderBypassRules(res.bypassRules);
});

els.saveOptions.addEventListener("click", async () => {
  els.saveOptions.disabled = true;
  els.optionsNote.hidden = false;
  els.optionsNote.textContent = "Saving…";
  const split = (val) =>
    String(val || "")
      .split(",")
      .map((s) => s.trim())
      .filter(Boolean);
  try {
    const res = await api.runtime.sendMessage({
      type: "afflux:saveOptions",
      enabled: els.optEnabled.checked,
      overlayEnabled: els.optOverlay.checked,
      altClickEnabled: els.optAltClick.checked,
      interceptRules: {
        mimeEnabled: els.optMimeEnabled.checked,
        mimeTypes: split(els.optMimeList.value),
        extEnabled: els.optExtEnabled.checked,
        extensions: split(els.optExtList.value),
      },
    });
    els.optionsNote.textContent = res && res.ok ? "Saved rules." : "Could not save rules.";
  } catch {
    els.optionsNote.textContent = "Save failed.";
  } finally {
    els.saveOptions.disabled = false;
  }
});

(async () => {
  const initialHash = (globalThis.location && globalThis.location.hash.replace(/^#/, "")) || "connection";
  showSection(initialHash);
  await Promise.all([loadOptions(), checkConn(false)]);
})();
