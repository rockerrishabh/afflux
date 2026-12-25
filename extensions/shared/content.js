// Afflux content script (Ch. 10):
//   1. Floating IDM-style "Download with Afflux" overlay on HTML5 <video> elements.
//      Rendered inside a closed Shadow DOM so page styles/scripts cannot interfere.
//   2. On-demand link collector for the popup's "Grab all links" batch handoff.
//
// Zero innerHTML, zero cookies/secrets touched, respects extension enabled toggle
// and per-site bypassHosts.
"use strict";

(() => {
  if (globalThis.__affluxContentInitialized) return;
  globalThis.__affluxContentInitialized = true;

  const api = globalThis.browser || globalThis.chrome;
  if (!api || !api.runtime || !api.runtime.sendMessage) return;

  const MIN_VIDEO_WIDTH = 200;
  const MIN_VIDEO_HEIGHT = 120;
  const MAX_COLLECTED_LINKS = 500;

  let overlayEnabled = true;
  let dismissedForPage = false;
  let activeVideo = null;
  let hostEl = null;
  let actionBtn = null;
  let hideTimer = null;

  const MEDIA_EXT = new Set([
    "mp4", "webm", "mkv", "mov", "flv", "avi", "m4v", "ts",
    "mp3", "m4a", "aac", "ogg", "opus", "flac", "wav", "m3u8", "mpd",
  ]);
  const ARCHIVE_EXT = new Set([
    "zip", "rar", "7z", "tar", "gz", "tgz", "bz2", "xz", "zst", "iso", "dmg",
  ]);
  const DOC_EXT = new Set([
    "pdf", "epub", "doc", "docx", "xls", "xlsx", "ppt", "pptx", "csv", "txt",
  ]);
  const IMAGE_EXT = new Set([
    "jpg", "jpeg", "png", "webp", "gif", "avif", "svg", "bmp", "tif", "tiff",
  ]);

  function extensionFromPath(pathname) {
    const seg = (pathname || "").split("/").pop() || "";
    const dot = seg.lastIndexOf(".");
    if (dot <= 0 || dot === seg.length - 1) return "";
    return seg.slice(dot + 1).toLowerCase();
  }

  function categorizeUrl(pathname, sourceTag) {
    const ext = extensionFromPath(pathname);
    if (sourceTag === "video" || sourceTag === "audio" || MEDIA_EXT.has(ext)) {
      return "media";
    }
    if (ARCHIVE_EXT.has(ext)) return "archive";
    if (DOC_EXT.has(ext)) return "document";
    if (sourceTag === "img" || IMAGE_EXT.has(ext)) return "image";
    return "other";
  }

  function filenameFromUrl(parsed) {
    const seg = (parsed.pathname || "").split("/").filter(Boolean).pop() || "";
    try {
      return decodeURIComponent(seg).slice(0, 120) || parsed.hostname;
    } catch {
      return seg.slice(0, 120) || parsed.hostname;
    }
  }

  function sanitizeHttpUrl(raw) {
    if (!raw || typeof raw !== "string") return null;
    try {
      const parsed = new URL(raw, location.href);
      if (parsed.protocol !== "http:" && parsed.protocol !== "https:") return null;
      if (parsed.username || parsed.password) return null;
      return parsed;
    } catch {
      return null;
    }
  }

  function collectPageLinks() {
    const seen = new Set();
    const out = [];

    const pushCandidate = (rawUrl, sourceTag) => {
      if (out.length >= MAX_COLLECTED_LINKS) return;
      const parsed = sanitizeHttpUrl(rawUrl);
      if (!parsed) return;
      if (seen.has(parsed.href)) return;
      seen.add(parsed.href);
      out.push({
        url: parsed.href,
        host: parsed.hostname,
        filename: filenameFromUrl(parsed),
        category: categorizeUrl(parsed.pathname, sourceTag),
      });
    };

    for (const el of document.querySelectorAll("a[href]")) {
      pushCandidate(el.getAttribute("href"), "a");
    }
    for (const el of document.querySelectorAll("video[src], video source[src]")) {
      const tag = el.tagName.toLowerCase();
      pushCandidate(el.getAttribute("src"), tag === "source" ? "video" : tag);
    }
    for (const el of document.querySelectorAll("audio[src], audio source[src]")) {
      const tag = el.tagName.toLowerCase();
      pushCandidate(el.getAttribute("src"), tag === "source" ? "audio" : tag);
    }
    for (const el of document.querySelectorAll("img[src]")) {
      const rect = el.getBoundingClientRect ? el.getBoundingClientRect() : null;
      const w = el.naturalWidth || (rect ? rect.width : 0);
      const h = el.naturalHeight || (rect ? rect.height : 0);
      if (w >= 200 && h >= 200) {
        pushCandidate(el.getAttribute("src"), "img");
      }
    }
    return out;
  }

  function resolveVideoSource(video) {
    const raw =
      video.currentSrc ||
      video.getAttribute("src") ||
      (video.querySelector("source[src]")?.getAttribute("src") || "");
    if (!raw) return "";
    if (raw.startsWith("blob:") || raw.startsWith("mediasource:")) return raw;
    try {
      return new URL(raw, document.baseURI || location.href).href;
    } catch {
      return raw;
    }
  }

  function ensureOverlay() {
    if (hostEl) return hostEl;
    hostEl = document.createElement("div");
    hostEl.style.cssText =
      "position:fixed;z-index:2147483647;display:none;pointer-events:auto;";
    const shadow = hostEl.attachShadow({ mode: "closed" });

    const style = document.createElement("style");
    style.textContent = `
      .pill {
        display: inline-flex;
        align-items: center;
        gap: 6px;
        background: rgba(17, 19, 24, 0.92);
        color: #f3f4f6;
        border: 1px solid rgba(59, 130, 246, 0.65);
        border-radius: 6px;
        padding: 5px 8px;
        font: 600 12px/1.2 system-ui, -apple-system, sans-serif;
        box-shadow: 0 4px 12px rgba(0, 0, 0, 0.35);
        backdrop-filter: blur(6px);
      }
      button {
        background: transparent;
        border: none;
        color: inherit;
        font: inherit;
        cursor: pointer;
        padding: 0;
      }
      .dl:hover { color: #60a5fa; }
      .dl:disabled { opacity: 0.6; cursor: default; }
      .close {
        font-size: 14px;
        opacity: 0.7;
        padding-left: 4px;
        border-left: 1px solid rgba(255, 255, 255, 0.18);
      }
      .close:hover { opacity: 1; }
    `;

    const pill = document.createElement("div");
    pill.className = "pill";

    actionBtn = document.createElement("button");
    actionBtn.type = "button";
    actionBtn.className = "dl";
    actionBtn.textContent = "↓ Download with Afflux";
    actionBtn.addEventListener("click", async (ev) => {
      ev.stopPropagation();
      ev.preventDefault();
      if (!activeVideo) return;
      const src = resolveVideoSource(activeVideo);
      actionBtn.disabled = true;
      actionBtn.textContent = "Sending…";
      try {
        const res = await api.runtime.sendMessage({
          type: "afflux:enqueueOverlayVideo",
          src,
          pageUrl: location.href,
        });
        if (res && res.ok) {
          actionBtn.textContent = res.mode === "media" ? "Sent page to Afflux" : "Queued in Afflux";
        } else {
          actionBtn.textContent = (res && res.message) || "Afflux unavailable";
        }
      } catch {
        actionBtn.textContent = "Afflux unavailable";
      }
      setTimeout(() => {
        if (actionBtn) {
          actionBtn.disabled = false;
          actionBtn.textContent = "↓ Download with Afflux";
        }
      }, 2200);
    });

    const closeBtn = document.createElement("button");
    closeBtn.type = "button";
    closeBtn.className = "close";
    closeBtn.title = "Hide on this page";
    closeBtn.textContent = "×";
    closeBtn.addEventListener("click", (ev) => {
      ev.stopPropagation();
      ev.preventDefault();
      dismissedForPage = true;
      hideOverlay();
    });

    pill.append(actionBtn, closeBtn);
    shadow.append(style, pill);

    hostEl.addEventListener("pointerenter", () => {
      if (hideTimer) {
        clearTimeout(hideTimer);
        hideTimer = null;
      }
    });
    hostEl.addEventListener("pointerleave", () => scheduleHide());

    (document.documentElement || document.body).appendChild(hostEl);
    return hostEl;
  }

  function positionOverlay(video) {
    if (!overlayEnabled || dismissedForPage) return;
    const rect = video.getBoundingClientRect();
    if (rect.width < MIN_VIDEO_WIDTH || rect.height < MIN_VIDEO_HEIGHT) {
      hideOverlay();
      return;
    }
    if (rect.bottom <= 0 || rect.right <= 0 || rect.top >= window.innerHeight || rect.left >= window.innerWidth) {
      hideOverlay();
      return;
    }
    const el = ensureOverlay();
    activeVideo = video;
    const top = Math.max(8, rect.top + 10);
    const right = Math.max(8, window.innerWidth - rect.right + 10);
    el.style.top = `${top}px`;
    el.style.right = `${right}px`;
    el.style.display = "block";
  }

  function hideOverlay() {
    if (hideTimer) {
      clearTimeout(hideTimer);
      hideTimer = null;
    }
    if (hostEl) hostEl.style.display = "none";
    activeVideo = null;
  }

  function scheduleHide() {
    if (hideTimer) clearTimeout(hideTimer);
    hideTimer = setTimeout(() => hideOverlay(), 350);
  }

  function bindVideo(video) {
    if (video.dataset.affluxBound === "1") return;
    video.dataset.affluxBound = "1";
    video.addEventListener("pointerenter", () => {
      if (hideTimer) {
        clearTimeout(hideTimer);
        hideTimer = null;
      }
      positionOverlay(video);
    });
    video.addEventListener("pointerleave", () => scheduleHide());
  }

  function scanVideos(root) {
    if (!root || !root.querySelectorAll) return;
    for (const v of root.querySelectorAll("video")) {
      bindVideo(v);
    }
  }

  function refreshConfig() {
    try {
      const p = api.runtime.sendMessage({
        type: "afflux:getContentConfig",
        host: location.hostname,
      });
      if (p && typeof p.then === "function") {
        p.then((cfg) => {
          overlayEnabled = !(cfg && cfg.enabled === false);
          if (!overlayEnabled) hideOverlay();
        }).catch(() => {});
      }
    } catch {
      overlayEnabled = false;
    }
  }

  window.addEventListener(
    "scroll",
    () => {
      if (activeVideo && hostEl && hostEl.style.display === "block") {
        positionOverlay(activeVideo);
      }
    },
    { passive: true },
  );
  window.addEventListener("resize", () => {
    if (activeVideo && hostEl && hostEl.style.display === "block") {
      positionOverlay(activeVideo);
    }
  });

  if (api.storage && api.storage.onChanged) {
    api.storage.onChanged.addListener((changes, area) => {
      if (area !== "local") return;
      if ("afflux_enabled" in changes || "afflux_bypass_hosts" in changes) {
        refreshConfig();
      }
    });
  }

  api.runtime.onMessage.addListener((msg, _sender, sendResponse) => {
    if (!msg || typeof msg.type !== "string") return undefined;
    if (msg.type === "afflux:collectLinks") {
      sendResponse({
        pageUrl: location.href,
        links: collectPageLinks(),
      });
      return true;
    }
    return undefined;
  });

  refreshConfig();
  scanVideos(document);

  if (typeof MutationObserver !== "undefined") {
    const observer = new MutationObserver((mutations) => {
      for (const m of mutations) {
        for (const node of m.addedNodes) {
          if (node.nodeType !== 1) continue;
          if (node.tagName === "VIDEO") bindVideo(node);
          else scanVideos(node);
        }
      }
    });
    const root = document.documentElement || document.body;
    if (root) observer.observe(root, { childList: true, subtree: true });
  }
})();
