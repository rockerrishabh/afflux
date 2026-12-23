"use strict";

const api = globalThis.browser || globalThis.chrome;

const els = {
  status: document.getElementById("status"),
  enabled: document.getElementById("enabled"),
  currentHost: document.getElementById("current-host"),
  addBypass: document.getElementById("add-bypass"),
  bypassList: document.getElementById("bypass-list"),
  empty: document.getElementById("empty"),
  downloads: document.getElementById("downloads"),
};

let currentHostname = null;

function formatBytes(n) {
  if (n === null || n === undefined) return "?";
  if (n < 1024) return `${n} B`;
  const units = ["KB", "MB", "GB", "TB"];
  let v = n / 1024;
  let i = 0;
  while (v >= 1024 && i < units.length - 1) {
    v /= 1024;
    i += 1;
  }
  return `${v.toFixed(1)} ${units[i]}`;
}

function renderDownloads(rows) {
  els.downloads.replaceChildren();
  els.empty.style.display = rows.length ? "none" : "";
  for (const row of rows) {
    const li = document.createElement("li");
    li.className = "download";

    const title = document.createElement("div");
    title.className = "download-title";
    title.textContent = row.filename || "download";
    li.appendChild(title);

    const meta = document.createElement("div");
    meta.className = "download-meta";
    let metaText = `${row.host || ""} · ${row.state || ""}`;
    if (row.total_bytes) {
      const pct = Math.min(100, Math.round((100 * row.downloaded_bytes) / row.total_bytes));
      metaText += ` · ${pct}% of ${formatBytes(row.total_bytes)}`;
    } else {
      metaText += ` · ${formatBytes(row.downloaded_bytes)}`;
    }
    if (row.state === "downloading" && row.speed_bps > 0) {
      metaText += ` · ${formatBytes(row.speed_bps)}/s`;
    }
    if (row.error_code) metaText += ` · error: ${row.error_code}`;
    meta.textContent = metaText;
    li.appendChild(meta);

    if (row.total_bytes > 0) {
      const bar = document.createElement("div");
      bar.className = "progress";
      const fill = document.createElement("div");
      fill.className = "progress-fill";
      fill.style.width = `${Math.min(100, (100 * row.downloaded_bytes) / row.total_bytes)}%`;
      bar.appendChild(fill);
      li.appendChild(bar);
    }

    els.downloads.appendChild(li);
  }
}

function renderBypass(hosts) {
  els.bypassList.replaceChildren();
  for (const host of [...hosts].sort()) {
    const li = document.createElement("li");
    const name = document.createElement("span");
    name.textContent = host;
    const remove = document.createElement("button");
    remove.type = "button";
    remove.textContent = "Remove";
    remove.addEventListener("click", async () => {
      const res = await api.runtime.sendMessage({
        type: "afflux:removeBypass",
        host,
      });
      if (res) renderBypass(res.bypassHosts || []);
      void refresh();
    });
    li.append(name, remove);
    els.bypassList.appendChild(li);
  }
  els.addBypass.disabled =
    !currentHostname || hosts.includes(currentHostname);
}

async function refresh() {
  let state;
  try {
    state = await api.runtime.sendMessage({ type: "afflux:getState" });
  } catch {
    state = null;
  }
  if (!state) {
    els.status.textContent = "unavailable";
    els.status.className = "status disconnected";
    return;
  }
  els.status.textContent = state.connected ? "connected" : "daemon unreachable";
  els.status.className = `status ${state.connected ? "connected-state" : "disconnected"}`;
  els.enabled.checked = state.enabled !== false;
  renderBypass(state.bypassHosts || []);
  renderDownloads(state.downloads || []);
}

els.enabled.addEventListener("change", async () => {
  await api.runtime.sendMessage({
    type: "afflux:setEnabled",
    enabled: els.enabled.checked,
  });
});

els.addBypass.addEventListener("click", async () => {
  if (!currentHostname) return;
  const res = await api.runtime.sendMessage({
    type: "afflux:addBypass",
    host: currentHostname,
  });
  if (res) renderBypass(res.bypassHosts || []);
});

api.runtime.onMessage.addListener((msg) => {
  if (msg && msg.type === "afflux:downloads_changed") void refresh();
});

(async () => {
  try {
    const tabs = await api.tabs.query({ active: true, currentWindow: true });
    const url = tabs && tabs[0] && tabs[0].url;
    if (url) currentHostname = new URL(url).hostname || null;
  } catch {
    currentHostname = null;
  }
  els.currentHost.textContent = currentHostname || "";
  els.addBypass.disabled = !currentHostname;
  await refresh();
})();
