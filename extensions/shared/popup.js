"use strict";

const api = globalThis.browser || globalThis.chrome;

const els = {
  status: document.getElementById("status"),
  openOptionsTop: document.getElementById("open-options-top"),
  openOptionsFooter: document.getElementById("open-options-footer"),
  disconnectedCard: document.getElementById("disconnected-card"),
  disconnectedMsg: document.getElementById("disconnected-msg"),
  reconnectBtn: document.getElementById("reconnect-btn"),
  openDiagnosticsBtn: document.getElementById("open-diagnostics-btn"),
  enabled: document.getElementById("enabled"),
  currentHost: document.getElementById("current-host"),
  bypassScopeLabel: document.getElementById("bypass-scope-label"),
  addBypass: document.getElementById("add-bypass"),
  bypassList: document.getElementById("bypass-list"),
  mediaHandoff: document.getElementById("media-handoff"),
  sendMedia: document.getElementById("send-media"),
  mediaStatus: document.getElementById("media-status"),
  snifferSection: document.getElementById("sniffer-section"),
  mediaCount: document.getElementById("media-count"),
  clearMedia: document.getElementById("clear-media"),
  mediaList: document.getElementById("media-list"),
  snifferStatus: document.getElementById("sniffer-status"),
  grabLinks: document.getElementById("grab-links"),
  batchPanel: document.getElementById("batch-panel"),
  linkFilters: document.getElementById("link-filters"),
  selectAllLinks: document.getElementById("select-all-links"),
  clearLinks: document.getElementById("clear-links"),
  sendSelectedLinks: document.getElementById("send-selected-links"),
  linksPager: document.getElementById("links-pager"),
  linksPrev: document.getElementById("links-prev"),
  linksNext: document.getElementById("links-next"),
  linksPageInfo: document.getElementById("links-page-info"),
  linksList: document.getElementById("links-list"),
  batchStatus: document.getElementById("batch-status"),
  dlCount: document.getElementById("dl-count"),
  empty: document.getElementById("empty"),
  downloads: document.getElementById("downloads"),
  dlActionStatus: document.getElementById("dl-action-status"),
  footerMeta: document.getElementById("footer-meta"),
};

let currentHostname = null;
let currentTabUrl = null;
let currentTabId = null;
let isConnected = false;
const LINKS_PAGE_SIZE = 100;
const MAX_BATCH_SUBMIT = 100;
let grabbedLinks = [];
let activeCategory = "all";
let currentLinksPage = 0;
const selectedUrls = new Set();

function openOptions(hash = "") {
  if (api.tabs && api.tabs.create && api.runtime && api.runtime.getURL) {
    void api.tabs.create({ url: api.runtime.getURL(`options.html${hash}`) });
  } else if (api.runtime && api.runtime.openOptionsPage) {
    void api.runtime.openOptionsPage();
  }
}

function isYouTubePageUrl(raw) {
  try {
    const u = new URL(raw);
    if (u.protocol !== "http:" && u.protocol !== "https:") return false;
    const h = u.hostname.toLowerCase();
    return (
      h === "youtube.com" ||
      h === "www.youtube.com" ||
      h === "m.youtube.com" ||
      h === "music.youtube.com" ||
      h === "youtu.be"
    );
  } catch {
    return false;
  }
}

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

function renderMedia(items) {
  els.mediaList.replaceChildren();
  els.mediaCount.textContent = String(items.length);
  els.snifferSection.hidden = items.length === 0;
  for (const item of items) {
    const li = document.createElement("li");
    li.className = "media-item";

    const info = document.createElement("div");
    info.className = "media-info";

    const title = document.createElement("div");
    title.className = "download-title";
    title.textContent = item.filename || item.kind;
    info.appendChild(title);

    const meta = document.createElement("div");
    meta.className = "download-meta";
    const size = item.sizeBytes ? ` · ${formatBytes(item.sizeBytes)}` : "";
    const modeLabel = item.isManifest ? "stream" : "direct";
    meta.textContent = `${item.kind.toUpperCase()} (${modeLabel}) · ${item.host}${size}`;
    info.appendChild(meta);

    const btn = document.createElement("button");
    btn.type = "button";
    btn.className = "btn-primary btn-sm";
    btn.textContent = "Download";
    btn.addEventListener("click", async () => {
      btn.disabled = true;
      els.snifferStatus.hidden = false;
      els.snifferStatus.textContent = "Sending to Afflux…";
      try {
        const res = await api.runtime.sendMessage({
          type: "afflux:sendMediaItem",
          url: item.url,
          filename: item.filename,
          isManifest: !!item.isManifest,
          referer: currentTabUrl,
        });
        if (res && res.ok) {
          els.snifferStatus.textContent =
            res.mode === "media"
              ? "Sent adaptive stream to Afflux (requires ffmpeg sidecar)."
              : "Queued in Afflux.";
          void refresh();
        } else {
          els.snifferStatus.textContent =
            (res && res.message) || "Failed to send media.";
        }
      } catch {
        els.snifferStatus.textContent = "Could not reach Afflux daemon.";
      } finally {
        btn.disabled = false;
      }
    });

    li.append(info, btn);
    els.mediaList.appendChild(li);
  }
}

function filteredLinks() {
  if (activeCategory === "all") return grabbedLinks;
  return grabbedLinks.filter((l) => l.category === activeCategory);
}

function updateSelectedCount() {
  const n = selectedUrls.size;
  els.sendSelectedLinks.textContent =
    n > MAX_BATCH_SUBMIT
      ? `Send next ${MAX_BATCH_SUBMIT} (${n})`
      : `Send selected (${n})`;
  els.sendSelectedLinks.disabled = n === 0;
}

function renderLinks() {
  const rows = filteredLinks();
  const totalPages = Math.max(1, Math.ceil(rows.length / LINKS_PAGE_SIZE));
  if (currentLinksPage >= totalPages) currentLinksPage = totalPages - 1;
  const start = currentLinksPage * LINKS_PAGE_SIZE;
  const slice = rows.slice(start, start + LINKS_PAGE_SIZE);

  els.linksPager.hidden = rows.length <= LINKS_PAGE_SIZE;
  els.linksPrev.disabled = currentLinksPage <= 0;
  els.linksNext.disabled = currentLinksPage >= totalPages - 1;
  els.linksPageInfo.textContent = `${start + 1}–${start + slice.length} of ${rows.length}`;

  els.linksList.replaceChildren();
  for (const link of slice) {
    const li = document.createElement("li");
    li.className = "link-item";

    const label = document.createElement("label");
    const cb = document.createElement("input");
    cb.type = "checkbox";
    cb.checked = selectedUrls.has(link.url);
    cb.addEventListener("change", () => {
      if (cb.checked) selectedUrls.add(link.url);
      else selectedUrls.delete(link.url);
      updateSelectedCount();
    });

    const text = document.createElement("span");
    text.className = "link-text";
    text.textContent = `[${link.category}] ${link.filename} (${link.host})`;

    label.append(cb, text);
    li.appendChild(label);
    els.linksList.appendChild(li);
  }
  updateSelectedCount();
}

async function runDownloadAction(op, id, label) {
  els.dlActionStatus.hidden = false;
  els.dlActionStatus.textContent = `${label} #${id}…`;
  try {
    const res = await api.runtime.sendMessage({ type: op, id });
    if (res && res.ok) {
      els.dlActionStatus.textContent = `${label} requested for #${id}.`;
      void refresh();
    } else {
      els.dlActionStatus.textContent = (res && res.message) || `${label} failed.`;
    }
  } catch {
    els.dlActionStatus.textContent = "Could not reach Afflux daemon.";
  }
}

function renderDownloads(rows) {
  els.downloads.replaceChildren();
  els.dlCount.textContent = String(rows.length);
  els.empty.style.display = rows.length ? "none" : "";
  for (const row of rows.slice(0, 12)) {
    const li = document.createElement("li");
    li.className = "download";

    const top = document.createElement("div");
    top.className = "download-top";
    const title = document.createElement("div");
    title.className = "download-title";
    title.textContent = row.filename || "download";
    const idTag = document.createElement("span");
    idTag.className = "download-id";
    idTag.textContent = `#${row.id}`;
    top.append(title, idTag);
    li.appendChild(top);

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
    if (row.error_code) metaText += ` · ${row.error_code}`;
    meta.textContent = metaText;
    li.appendChild(meta);

    if (row.total_bytes > 0) {
      const bar = document.createElement("div");
      bar.className = "progress";
      const fill = document.createElement("div");
      fill.className = row.state === "failed" || row.state === "remote_changed"
        ? "progress-fill failed"
        : "progress-fill";
      fill.style.width = `${Math.min(100, (100 * row.downloaded_bytes) / row.total_bytes)}%`;
      bar.appendChild(fill);
      li.appendChild(bar);
    }

    const canPause = row.state === "downloading" || row.state === "queued" || row.state === "probing";
    const canResume = row.state === "paused" || row.state === "failed";
    const canCancel = row.state !== "completed" && row.state !== "canceled";
    if (canPause || canResume || canCancel) {
      const actions = document.createElement("div");
      actions.className = "download-actions";
      if (canPause) {
        const b = document.createElement("button");
        b.type = "button";
        b.className = "btn-secondary btn-sm";
        b.textContent = "Pause";
        b.disabled = !isConnected;
        b.addEventListener("click", () => void runDownloadAction("afflux:pauseDownload", row.id, "Pause"));
        actions.appendChild(b);
      }
      if (canResume) {
        const b = document.createElement("button");
        b.type = "button";
        b.className = "btn-secondary btn-sm";
        b.textContent = "Resume";
        b.disabled = !isConnected;
        b.addEventListener("click", () => void runDownloadAction("afflux:resumeDownload", row.id, "Resume"));
        actions.appendChild(b);
      }
      if (canCancel) {
        const b = document.createElement("button");
        b.type = "button";
        b.className = "btn-danger-ghost";
        b.textContent = "Cancel";
        b.disabled = !isConnected;
        let armed = false;
        let armTimer = null;
        b.addEventListener("click", () => {
          if (!armed) {
            armed = true;
            b.textContent = "Confirm?";
            armTimer = setTimeout(() => {
              armed = false;
              b.textContent = "Cancel";
            }, 4000);
            return;
          }
          if (armTimer) clearTimeout(armTimer);
          armed = false;
          void runDownloadAction("afflux:cancelDownload", row.id, "Cancel");
        });
        actions.appendChild(b);
      }
      li.appendChild(actions);
    }

    els.downloads.appendChild(li);
  }
}

function renderBypass(bypassRules, fallbackHosts) {
  els.bypassList.replaceChildren();
  const rules = Array.isArray(bypassRules) && bypassRules.length > 0
    ? bypassRules
    : (fallbackHosts || []).map((host) => ({ host, includeSubdomains: true }));
  const sorted = [...rules].sort((a, b) => a.host.localeCompare(b.host));
  for (const rule of sorted) {
    const li = document.createElement("li");
    const label = document.createElement("div");
    label.className = "bypass-label";
    const name = document.createElement("span");
    name.textContent = rule.host;
    const scope = document.createElement("span");
    scope.className = "muted-small";
    scope.textContent = rule.includeSubdomains !== false ? "Subdomains included" : "Host only";
    label.append(name, scope);

    const remove = document.createElement("button");
    remove.type = "button";
    remove.className = "btn-danger-ghost";
    remove.textContent = "Remove";
    remove.addEventListener("click", async () => {
      const res = await api.runtime.sendMessage({
        type: "afflux:removeBypass",
        host: rule.host,
      });
      if (res) renderBypass(res.bypassRules, res.bypassHosts);
      void refresh();
    });
    li.append(label, remove);
    els.bypassList.appendChild(li);
  }
  const already = sorted.some((r) => r.host === currentHostname);
  els.addBypass.disabled = !currentHostname || already;
  els.bypassScopeLabel.textContent = already ? "Bypassed (subdomains rule active)" : "Includes subdomains";
}

async function refreshMedia() {
  if (currentTabId === null) return;
  try {
    const res = await api.runtime.sendMessage({
      type: "afflux:getTabMedia",
      tabId: currentTabId,
    });
    renderMedia((res && res.items) || []);
  } catch {
    renderMedia([]);
  }
}

async function loadLastError() {
  try {
    const res = await api.runtime.sendMessage({ type: "afflux:getLastError" });
    if (res && res.error && res.error.message) {
      els.dlActionStatus.hidden = false;
      els.dlActionStatus.textContent = `Last context menu error: ${res.error.message}`;
    }
  } catch {
    // Ignore session error.
  }
}

async function loadPreGrabbed() {
  if (currentTabId === null) return;
  try {
    const res = await api.runtime.sendMessage({
      type: "afflux:getGrabbedLinks",
      tabId: currentTabId,
    });
    if (res && Array.isArray(res.links) && res.links.length > 0) {
      grabbedLinks = res.links;
      els.batchPanel.hidden = false;
      els.batchStatus.hidden = false;
      els.batchStatus.textContent = `Loaded ${grabbedLinks.length} links from context menu.`;
      renderLinks();
      await api.runtime.sendMessage({ type: "afflux:clearGrabbedLinks" });
    }
  } catch {
    // Ignore session error.
  }
}

async function refresh() {
  let state;
  try {
    state = await api.runtime.sendMessage({ type: "afflux:getState" });
  } catch {
    state = null;
  }
  if (!state) {
    isConnected = false;
    els.status.textContent = "Disconnected";
    els.status.className = "status-pill disconnected";
    els.disconnectedCard.hidden = false;
    return;
  }
  isConnected = !!state.connected;
  els.status.textContent = isConnected ? "Connected" : "Disconnected";
  els.status.className = `status-pill ${isConnected ? "connected-state" : "disconnected"}`;
  els.disconnectedCard.hidden = isConnected;
  els.enabled.checked = state.enabled !== false;
  if (state.extensionVersion && state.protocolVersion) {
    els.footerMeta.textContent = `Native messaging · IPC v${state.protocolVersion} · v${state.extensionVersion}`;
  }
  renderBypass(state.bypassRules, state.bypassHosts);
  renderDownloads(state.downloads || []);
}

els.openOptionsTop.addEventListener("click", () => openOptions("#connection"));
els.openOptionsFooter.addEventListener("click", () => openOptions(""));
els.openDiagnosticsBtn.addEventListener("click", () => openOptions("#connection"));

els.reconnectBtn.addEventListener("click", async () => {
  els.reconnectBtn.disabled = true;
  els.disconnectedMsg.textContent = "Reconnecting to Native Messaging Host…";
  try {
    const res = await api.runtime.sendMessage({ type: "afflux:reconnect" });
    if (res && res.connected) {
      els.disconnectedMsg.textContent = "Connected.";
    } else {
      els.disconnectedMsg.textContent =
        (res && res.message) || "affluxd is not responding. Check Options → Connection.";
    }
  } catch {
    els.disconnectedMsg.textContent = "Failed to reach extension background worker.";
  } finally {
    els.reconnectBtn.disabled = false;
    void refresh();
  }
});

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
    includeSubdomains: true,
  });
  if (res) renderBypass(res.bypassRules, res.bypassHosts);
});

els.clearMedia.addEventListener("click", async () => {
  if (currentTabId === null) return;
  await api.runtime.sendMessage({
    type: "afflux:clearTabMedia",
    tabId: currentTabId,
  });
  els.snifferStatus.hidden = true;
  renderMedia([]);
});

els.grabLinks.addEventListener("click", async () => {
  if (currentTabId === null) return;
  els.grabLinks.disabled = true;
  els.batchPanel.hidden = false;
  els.batchStatus.hidden = false;
  els.batchStatus.textContent = "Scanning page…";
  try {
    const res = await api.runtime.sendMessage({
      type: "afflux:collectTabLinks",
      tabId: currentTabId,
    });
    grabbedLinks = (res && Array.isArray(res.links) && res.links) || [];
    currentLinksPage = 0;
    selectedUrls.clear();
    els.batchStatus.textContent =
      grabbedLinks.length > 0
        ? `Found ${grabbedLinks.length} links.`
        : "No downloadable links found on this page.";
    renderLinks();
  } catch {
    grabbedLinks = [];
    currentLinksPage = 0;
    selectedUrls.clear();
    els.batchStatus.textContent =
      "Reload this tab after installing/updating the extension to scan links.";
    renderLinks();
  } finally {
    els.grabLinks.disabled = false;
  }
});

els.linkFilters.addEventListener("click", (ev) => {
  const btn = ev.target && ev.target.closest("button[data-cat]");
  if (!btn) return;
  activeCategory = btn.dataset.cat || "all";
  currentLinksPage = 0;
  for (const child of els.linkFilters.querySelectorAll("button[data-cat]")) {
    child.classList.toggle("active", child === btn);
  }
  renderLinks();
});

els.linksPrev.addEventListener("click", () => {
  if (currentLinksPage > 0) {
    currentLinksPage -= 1;
    renderLinks();
  }
});

els.linksNext.addEventListener("click", () => {
  currentLinksPage += 1;
  renderLinks();
});

els.selectAllLinks.addEventListener("click", () => {
  const start = currentLinksPage * LINKS_PAGE_SIZE;
  for (const link of filteredLinks().slice(start, start + LINKS_PAGE_SIZE)) {
    selectedUrls.add(link.url);
  }
  renderLinks();
});

els.clearLinks.addEventListener("click", () => {
  selectedUrls.clear();
  renderLinks();
});

els.sendSelectedLinks.addEventListener("click", async () => {
  if (selectedUrls.size === 0) return;
  els.sendSelectedLinks.disabled = true;
  const batchUrls = [...selectedUrls].slice(0, MAX_BATCH_SUBMIT);
  els.batchStatus.hidden = false;
  els.batchStatus.textContent = `Sending ${batchUrls.length} link(s) to Afflux…`;
  const byUrl = new Map(grabbedLinks.map((l) => [l.url, l]));
  const links = batchUrls.map((url) => {
    const row = byUrl.get(url);
    return { url, filename: row ? row.filename : null };
  });
  try {
    const res = await api.runtime.sendMessage({
      type: "afflux:sendBatchLinks",
      links,
      referer: currentTabUrl,
    });
    for (const url of batchUrls) selectedUrls.delete(url);
    const q = (res && res.queued) || 0;
    const f = (res && res.failed) || 0;
    const m = (res && res.skippedManifests) || 0;
    const parts = [`Queued ${q}`];
    if (f > 0) parts.push(`failed ${f}`);
    if (m > 0) parts.push(`skipped ${m} manifest(s)`);
    if (selectedUrls.size > 0) parts.push(`${selectedUrls.size} still selected`);
    els.batchStatus.textContent = `${parts.join(", ")}.`;
    renderLinks();
    void refresh();
  } catch {
    els.batchStatus.textContent = "Could not reach Afflux daemon.";
    updateSelectedCount();
  }
});

els.sendMedia.addEventListener("click", async () => {
  if (!currentTabUrl) return;
  els.sendMedia.disabled = true;
  els.mediaStatus.hidden = false;
  els.mediaStatus.textContent = "Sending to Afflux…";
  try {
    const res = await api.runtime.sendMessage({
      type: "afflux:enqueueMedia",
      url: currentTabUrl,
    });
    if (res && res.ok) {
      els.mediaStatus.textContent = "Sent page to Afflux — extracting metadata…";
      void refresh();
    } else {
      els.mediaStatus.textContent =
        (res && res.message) || "Media extractor is not available yet.";
    }
  } catch {
    els.mediaStatus.textContent = "Could not reach Afflux daemon.";
  } finally {
    els.sendMedia.disabled = false;
  }
});

api.runtime.onMessage.addListener((msg) => {
  if (msg && msg.type === "afflux:downloads_changed") void refresh();
  if (msg && msg.type === "afflux:media_changed" && msg.tabId === currentTabId) {
    void refreshMedia();
  }
});

(async () => {
  try {
    const tabs = await api.tabs.query({ active: true, currentWindow: true });
    const tab = tabs && tabs[0];
    if (tab) {
      currentTabId = typeof tab.id === "number" ? tab.id : null;
      if (tab.url) {
        currentTabUrl = tab.url;
        currentHostname = new URL(tab.url).hostname || null;
      }
    }
  } catch {
    currentTabId = null;
    currentTabUrl = null;
    currentHostname = null;
  }
  els.currentHost.textContent = currentHostname || "No active web page";
  els.addBypass.disabled = !currentHostname;
  els.mediaHandoff.hidden = !currentTabUrl || !isYouTubePageUrl(currentTabUrl);
  await Promise.all([refresh(), refreshMedia(), loadPreGrabbed(), loadLastError()]);
})();
