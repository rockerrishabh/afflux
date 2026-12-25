"use strict";

const api = globalThis.browser || globalThis.chrome;

const els = {
  status: document.getElementById("status"),
  enabled: document.getElementById("enabled"),
  currentHost: document.getElementById("current-host"),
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
  empty: document.getElementById("empty"),
  downloads: document.getElementById("downloads"),
};

let currentHostname = null;
let currentTabUrl = null;
let currentTabId = null;
const LINKS_PAGE_SIZE = 100;
const MAX_BATCH_SUBMIT = 100;
let grabbedLinks = [];
let activeCategory = "all";
let currentLinksPage = 0;
const selectedUrls = new Set();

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
    if (item.isManifest) {
      btn.textContent = "Copy URL";
      btn.title = "Adaptive HLS/DASH stream — paste into Afflux desktop Media Extractor";
      btn.addEventListener("click", async () => {
        els.snifferStatus.hidden = false;
        try {
          await navigator.clipboard.writeText(item.url);
          els.snifferStatus.textContent =
            "Copied manifest URL — open Afflux desktop Media Extractor.";
        } catch {
          els.snifferStatus.textContent =
            "Clipboard unavailable — adaptive streams require Afflux desktop.";
        }
      });
    } else {
      btn.textContent = "Send";
      btn.addEventListener("click", async () => {
        btn.disabled = true;
        els.snifferStatus.hidden = false;
        els.snifferStatus.textContent = "Sending to Afflux…";
        try {
          const res = await api.runtime.sendMessage({
            type: "afflux:sendMediaItem",
            url: item.url,
            filename: item.filename,
            isManifest: false,
            referer: currentTabUrl,
          });
          if (res && res.ok) {
            els.snifferStatus.textContent =
              res.mode === "media" ? "Sent stream to Afflux." : "Queued in Afflux.";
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
    }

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
      ? `Send next ${MAX_BATCH_SUBMIT} (${n} selected)`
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
  els.addBypass.disabled = !currentHostname || hosts.includes(currentHostname);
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
    const res = await api.tabs.sendMessage(currentTabId, {
      type: "afflux:collectLinks",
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
      els.mediaStatus.textContent = "Sent to Afflux.";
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
  els.currentHost.textContent = currentHostname || "";
  els.addBypass.disabled = !currentHostname;
  els.mediaHandoff.hidden = !currentTabUrl || !isYouTubePageUrl(currentTabUrl);
  await Promise.all([refresh(), refreshMedia()]);
})();
