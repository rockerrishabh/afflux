// Afflux browser background logic (Chromium MV3 service worker and Firefox
// background page share this file).
//
// Interception flow: when the browser starts an HTTP/HTTPS download and
// interception is enabled for its host, gather URL + filename hint + cookies
// + User-Agent + Referer, hand the download to affluxd via afflux-nmh, and
// only then cancel the browser's own download. If the handoff fails, the
// browser download proceeds (or is restarted on Firefox, where there is no
// determining-filename hook) -- a failed handoff never loses the download.
"use strict";

const AFFLUX_STORAGE_ENABLED = "afflux_enabled";
const AFFLUX_STORAGE_BYPASS = "afflux_bypass_hosts";
const AFFLUX_STORAGE_BYPASS_RULES = "afflux_bypass_rules";
const AFFLUX_STORAGE_OVERLAY = "afflux_overlay_enabled";
const AFFLUX_STORAGE_ALT_CLICK = "afflux_alt_click_enabled";
const AFFLUX_STORAGE_INTERCEPT_RULES = "afflux_intercept_rules";
const SESSION_GRABBED_KEY = "afflux_grabbed_links";
const SESSION_LAST_ERROR_KEY = "afflux_last_error";
const DEFAULT_INTERCEPT_RULES = {
  mimeEnabled: true,
  mimeTypes: ["application/zip", "application/x-7z-compressed", "application/octet-stream"],
  extEnabled: true,
  extensions: ["iso", "7z", "mkv", "zip", "tar", "gz", "xz", "exe", "msi", "deb", "appimage"],
};
const MAX_MEDIA_PER_TAB = 50;
const MIN_DIRECT_MEDIA_BYTES = 32 * 1024;
const MAX_BATCH_LINKS = 100;

const IGNORED_SEGMENT_EXT = new Set(["ts", "m4s", "cmfv", "cmfa", "vtt", "srt"]);
const MANIFEST_EXT = new Set(["m3u8", "mpd"]);
const VIDEO_EXT = new Set(["mp4", "webm", "mkv", "mov", "flv", "m4v", "avi"]);
const AUDIO_EXT = new Set(["mp3", "m4a", "aac", "ogg", "opus", "flac", "wav"]);
const CHUNK_QUERY_PARAMS = new Set(["range", "rn", "sq", "bytestart", "byteend"]);

function extFromPathname(pathname) {
  const seg = (pathname || "").split("/").pop() || "";
  const dot = seg.lastIndexOf(".");
  if (dot <= 0 || dot === seg.length - 1) return "";
  return seg.slice(dot + 1).toLowerCase();
}

function isManifestUrl(raw) {
  try {
    const u = new URL(raw);
    if (u.protocol !== "http:" && u.protocol !== "https:") return false;
    return MANIFEST_EXT.has(extFromPathname(u.pathname));
  } catch {
    return false;
  }
}

function hostFromUrl(raw) {
  if (!raw || typeof raw !== "string") return "";
  try {
    return new URL(raw).hostname.toLowerCase();
  } catch {
    return "";
  }
}

function isChunkedMediaUrl(parsed) {
  const host = parsed.hostname.toLowerCase();
  if (host === "googlevideo.com" || host.endsWith(".googlevideo.com")) {
    return true;
  }
  for (const key of parsed.searchParams.keys()) {
    if (CHUNK_QUERY_PARAMS.has(key.toLowerCase())) return true;
  }
  return false;
}

function isYouTubeUrl(raw) {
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

function headerValue(headers, name) {
  if (!Array.isArray(headers)) return "";
  const target = name.toLowerCase();
  for (const h of headers) {
    if (h && typeof h.name === "string" && h.name.toLowerCase() === target) {
      return typeof h.value === "string" ? h.value : "";
    }
  }
  return "";
}

function classifyMediaResponse(details) {
  if (!details || typeof details.tabId !== "number" || details.tabId < 0) return null;
  let parsed;
  try {
    parsed = new URL(details.url || "");
  } catch {
    return null;
  }
  if (parsed.protocol !== "http:" && parsed.protocol !== "https:") return null;
  if (parsed.username || parsed.password) return null;

  const statusCode = typeof details.statusCode === "number" ? details.statusCode : 200;
  if (statusCode < 200 || statusCode >= 400) return null;

  const ext = extFromPathname(parsed.pathname);
  if (IGNORED_SEGMENT_EXT.has(ext)) return null;
  if (isChunkedMediaUrl(parsed)) return null;

  const rawType = headerValue(details.responseHeaders, "content-type")
    .split(";")[0]
    .trim()
    .toLowerCase();

  let kind = null;
  let isManifest = false;
  if (
    ext === "m3u8" ||
    rawType === "application/vnd.apple.mpegurl" ||
    rawType === "application/x-mpegurl"
  ) {
    kind = "hls";
    isManifest = true;
  } else if (ext === "mpd" || rawType === "application/dash+xml") {
    kind = "dash";
    isManifest = true;
  } else if (VIDEO_EXT.has(ext) || rawType.startsWith("video/")) {
    kind = "video";
  } else if (AUDIO_EXT.has(ext) || rawType.startsWith("audio/")) {
    kind = "audio";
  } else {
    return null;
  }

  let sizeBytes = null;
  const contentRange = headerValue(details.responseHeaders, "content-range");
  if (statusCode === 206 && contentRange) {
    const m = /^bytes\s+(\d+)-\d+\/(\d+|\*)/i.exec(contentRange.trim());
    if (!m) return null;
    if (m[1] !== "0" && !isManifest) return null;
    if (m[2] !== "*") sizeBytes = Number(m[2]);
  } else {
    const cl = headerValue(details.responseHeaders, "content-length");
    if (cl && /^\d+$/.test(cl.trim())) {
      sizeBytes = Number(cl.trim());
    }
  }

  if (!isManifest && sizeBytes !== null && sizeBytes < MIN_DIRECT_MEDIA_BYTES) {
    return null;
  }

  const seg = (parsed.pathname || "").split("/").filter(Boolean).pop() || "";
  let filename = seg;
  try {
    filename = decodeURIComponent(seg);
  } catch {
    filename = seg;
  }
  if (!filename) filename = `${kind}-stream${isManifest ? `.${ext || kind}` : ""}`;

  const pageHost =
    hostFromUrl(details.initiator) ||
    hostFromUrl(details.documentUrl) ||
    hostFromUrl(details.originUrl) ||
    "";
  const dedupeKey = isManifest ? parsed.href : `${parsed.origin}${parsed.pathname}`;

  return {
    url: parsed.href,
    dedupeKey,
    host: parsed.hostname.toLowerCase(),
    pageHost,
    filename: filename.slice(0, 120),
    kind,
    contentType: rawType || (MANIFEST_EXT.has(ext) ? `application/${ext}` : kind),
    sizeBytes,
    isManifest,
    tabId: details.tabId,
    timestamp: Date.now(),
  };
}

function normalizeBypassHost(raw) {
  let s = String(raw || "").trim().toLowerCase();
  if (!s) return "";
  if (s.includes("://")) {
    try {
      s = new URL(s).hostname.toLowerCase();
    } catch {
      return "";
    }
  }
  s = s.replace(/^\*\./, "").replace(/\/.*$/, "").replace(/:\d+$/, "");
  if (!s || /\s/.test(s)) return "";
  return s;
}

function isHostMatchedByRule(host, rule) {
  if (!host || !rule || !rule.host) return false;
  const h = host.toLowerCase();
  const target = rule.host.toLowerCase();
  if (h === target) return true;
  return rule.includeSubdomains !== false && h.endsWith(`.${target}`);
}

function isHostBypassedByRules(host, rulesMap) {
  if (!host) return false;
  for (const rule of rulesMap.values()) {
    if (isHostMatchedByRule(host, rule)) return true;
  }
  return false;
}

function cloneDefaultInterceptRules() {
  return {
    mimeEnabled: DEFAULT_INTERCEPT_RULES.mimeEnabled,
    mimeTypes: [...DEFAULT_INTERCEPT_RULES.mimeTypes],
    extEnabled: DEFAULT_INTERCEPT_RULES.extEnabled,
    extensions: [...DEFAULT_INTERCEPT_RULES.extensions],
  };
}

function normalizeInterceptRules(raw) {
  if (!raw || typeof raw !== "object") return cloneDefaultInterceptRules();
  const normList = (arr, fallback, stripDot) => {
    if (!Array.isArray(arr)) return [...fallback];
    return [...new Set(arr.map((v) => String(v || "").trim().toLowerCase().replace(stripDot ? /^\./ : /^$/, "")).filter(Boolean))].slice(0, 64);
  };
  return {
    mimeEnabled: raw.mimeEnabled !== false,
    mimeTypes: normList(raw.mimeTypes, DEFAULT_INTERCEPT_RULES.mimeTypes, false),
    extEnabled: raw.extEnabled !== false,
    extensions: normList(raw.extensions, DEFAULT_INTERCEPT_RULES.extensions, true),
  };
}

const SESSION_MEDIA_KEY = "afflux_media_by_tab";
const CONTENT_SCRIPT_ALLOWED_OPS = new Set([
  "afflux:getContentConfig",
  "afflux:enqueueOverlayVideo",
  "afflux:altClickLink",
]);

class AffluxBackgroundImpl {
  api = null;
  bridge = null;
  enabled = true;
  overlayEnabled = true;
  altClickEnabled = true;
  bypassRules = new Map(); // host -> { host, includeSubdomains }
  interceptRules = cloneDefaultInterceptRules();
  downloads = new Map();
  mediaByTab = new Map();
  tabHosts = new Map();
  badgedTabs = new Set();
  subscribed = false;
  settingsReady = null;

  // Registered synchronously during startup (no await before addListener):
  // MV3 service workers must register event listeners synchronously or
  // cold-start events are missed. Stored settings load separately and every
  // handler awaits `settingsReady` before deciding to intercept.
  init(api) {
    this.api = api;
    this.bridge = new AffluxNativeBridge(api);
    this.settingsReady = this.#loadSettings();

    api.storage.onChanged.addListener((changes, area) => {
      if (area !== "local") return;
      if (AFFLUX_STORAGE_ENABLED in changes) {
        this.enabled = changes[AFFLUX_STORAGE_ENABLED].newValue !== false;
      }
      if (AFFLUX_STORAGE_OVERLAY in changes) {
        this.overlayEnabled = changes[AFFLUX_STORAGE_OVERLAY].newValue !== false;
      }
      if (AFFLUX_STORAGE_ALT_CLICK in changes) {
        this.altClickEnabled = changes[AFFLUX_STORAGE_ALT_CLICK].newValue !== false;
      }
      if (AFFLUX_STORAGE_INTERCEPT_RULES in changes) {
        this.interceptRules = normalizeInterceptRules(changes[AFFLUX_STORAGE_INTERCEPT_RULES].newValue);
      }
      if (AFFLUX_STORAGE_BYPASS_RULES in changes) {
        this.#setBypassFromRulesArray(changes[AFFLUX_STORAGE_BYPASS_RULES].newValue);
      } else if (AFFLUX_STORAGE_BYPASS in changes) {
        this.#setBypassFromLegacyArray(changes[AFFLUX_STORAGE_BYPASS].newValue);
      }
    });

    this.#registerContextMenus();

    this.bridge.onEvent((event) => this.#onBrowserEvent(event));
    this.bridge.onDisconnect(() => {
      // The daemon subscription died with the port; the next connection must
      // subscribe again and re-fetch the authoritative list.
      this.subscribed = false;
    });

    const downloads = api.downloads;
    if (downloads && downloads.onDeterminingFilename) {
      downloads.onDeterminingFilename.addListener((item, suggestFilename) => {
        let suggested = false;
        const suggestOnce = (suggestion) => {
          if (suggested) return;
          suggested = true;
          try {
            suggestFilename(suggestion);
          } catch {
            try {
              suggestFilename({ conflictAction: "uniquify" });
            } catch {
              // Determination already completed without us; nothing to do.
            }
          }
        };
        void this.#handleDetermining(item, suggestOnce);
        // Tell Chromium the suggestion will arrive asynchronously.
        return true;
      });
    }
    if (downloads && downloads.onCreated) {
      // Firefox (no determining-filename hook): cancel after handoff.
      downloads.onCreated.addListener((item) => {
        void this.#viaOnCreated(item);
      });
    }

    if (api.webRequest && api.webRequest.onHeadersReceived) {
      api.webRequest.onHeadersReceived.addListener(
        (details) => {
          void this.settingsReady.then(() => this.#onHeadersReceived(details));
        },
        {
          urls: ["http://*/*", "https://*/*"],
          types: ["media", "xmlhttprequest", "other", "sub_frame"],
        },
        ["responseHeaders"],
      );
    }

    if (api.tabs) {
      if (api.tabs.onRemoved) {
        api.tabs.onRemoved.addListener((tabId) => {
          this.mediaByTab.delete(tabId);
          this.tabHosts.delete(tabId);
          this.badgedTabs.delete(tabId);
          this.#persistSessionMedia();
        });
      }
      if (api.tabs.onUpdated) {
        api.tabs.onUpdated.addListener((tabId, changeInfo) => {
          if (changeInfo && typeof changeInfo.url === "string") {
            const nextHost = hostFromUrl(changeInfo.url);
            if (nextHost) this.tabHosts.set(tabId, nextHost);
            this.mediaByTab.delete(tabId);
            this.#persistSessionMedia();
            this.#clearTabBadgeOverride(tabId);
            this.#syncBadges();
            this.#notifyMediaChanged(tabId);
          }
        });
      }
      if (api.tabs.onActivated) {
        api.tabs.onActivated.addListener((info) => {
          if (info && typeof info.tabId === "number") {
            this.#syncBadges();
          }
        });
      }
    }

    api.runtime.onMessage.addListener((msg, sender, sendResponse) => {
      void this.#onRuntimeMessage(msg, sender).then(sendResponse);
      return true;
    });
  }

  #setBypassFromLegacyArray(arr) {
    const next = new Map();
    if (Array.isArray(arr)) {
      for (const raw of arr) {
        const host = normalizeBypassHost(raw);
        if (host) next.set(host, { host, includeSubdomains: true });
      }
    }
    this.bypassRules = next;
  }

  #setBypassFromRulesArray(arr) {
    const next = new Map();
    if (Array.isArray(arr)) {
      for (const entry of arr) {
        if (typeof entry === "string") {
          const host = normalizeBypassHost(entry);
          if (host) next.set(host, { host, includeSubdomains: true });
        } else if (entry && typeof entry === "object") {
          const host = normalizeBypassHost(entry.host);
          if (host) next.set(host, { host, includeSubdomains: entry.includeSubdomains !== false });
        }
      }
    }
    this.bypassRules = next;
  }

  #bypassRulesArray() {
    return [...this.bypassRules.values()].sort((a, b) => a.host.localeCompare(b.host));
  }

  #bypassHostsArray() {
    return [...this.bypassRules.keys()].sort();
  }

  async #persistBypass() {
    await this.api.storage.local.set({
      [AFFLUX_STORAGE_BYPASS]: this.#bypassHostsArray(),
      [AFFLUX_STORAGE_BYPASS_RULES]: this.#bypassRulesArray(),
    });
  }

  #registerContextMenus() {
    const cm = this.api && this.api.contextMenus;
    if (!cm || typeof cm.create !== "function") return;
    const ensureMenus = () => {
      const items = [
        { id: "afflux:download-link", title: "Download link with Afflux (Alt+Click)", contexts: ["link"] },
        { id: "afflux:send-media-page", title: "Send media page to Afflux", contexts: ["page", "video", "audio"] },
        { id: "afflux:grab-all-links", title: "Grab all links on page", contexts: ["page"] },
      ];
      for (const item of items) {
        try {
          cm.create(item, () => {
            // Swallow duplicate-id runtime.lastError on MV3 service-worker restart.
            void (this.api.runtime && this.api.runtime.lastError);
          });
        } catch {
          // Ignore duplicate creation errors.
        }
      }
    };
    if (typeof cm.removeAll === "function") {
      try {
        cm.removeAll(() => {
          void (this.api.runtime && this.api.runtime.lastError);
          ensureMenus();
        });
      } catch {
        ensureMenus();
      }
    } else {
      ensureMenus();
    }
    if (cm.onClicked && typeof cm.onClicked.addListener === "function") {
      cm.onClicked.addListener((info, tab) => {
        void this.#onContextMenuClick(info, tab);
      });
    }
  }

  async #onContextMenuClick(info, tab) {
    await this.settingsReady;
    if (!info || !info.menuItemId) return;
    const pageUrl = (tab && typeof tab.url === "string" ? tab.url : info.pageUrl) || null;
    try {
      switch (info.menuItemId) {
        case "afflux:download-link": {
          const linkUrl = typeof info.linkUrl === "string" ? info.linkUrl : "";
          if (!linkUrl) return;
          await this.#sendDirectDownload(linkUrl, null, pageUrl);
          try {
            await this.#ensureSubscribed();
          } catch {
            this.subscribed = false;
          }
          break;
        }
        case "afflux:send-media-page": {
          const src =
            (typeof info.srcUrl === "string" && info.srcUrl) || pageUrl || "";
          if (!src) return;
          await this.bridge.enqueueMedia({
            url: src,
            referer: pageUrl,
            userAgent: globalThis.navigator ? globalThis.navigator.userAgent : null,
          });
          break;
        }
        case "afflux:grab-all-links": {
          if (tab && typeof tab.id === "number") {
            const links = await this.#collectAllFrameLinks(tab.id);
            const session = this.api.storage && this.api.storage.session;
            if (session && session.set) {
              await session.set({ [SESSION_GRABBED_KEY]: { tabId: tab.id, links } }).catch(() => {});
            }
          }
          break;
        }
        default:
          break;
      }
    } catch (err) {
      const msg = (err && err.message) || "Context menu action failed";
      console.warn("[afflux]", msg);
      const session = this.api.storage && this.api.storage.session;
      if (session && session.set) {
        await session
          .set({ [SESSION_LAST_ERROR_KEY]: { message: msg, timestamp: Date.now() } })
          .catch(() => {});
      }
    }
  }

  async #collectAllFrameLinks(tabId) {
    if (!this.api.tabs || !this.api.tabs.sendMessage) return [];
    let frameIds = [0];
    if (this.api.webNavigation && typeof this.api.webNavigation.getAllFrames === "function") {
      try {
        const frames = await this.api.webNavigation.getAllFrames({ tabId });
        if (Array.isArray(frames) && frames.length > 0) {
          frameIds = [...new Set(frames.map((f) => f.frameId).filter((id) => typeof id === "number"))];
        }
      } catch {
        frameIds = [0];
      }
    }
    const results = await Promise.allSettled(
      frameIds.map((frameId) =>
        this.api.tabs.sendMessage(tabId, { type: "afflux:collectLinks" }, { frameId }),
      ),
    );
    const seen = new Set();
    const combined = [];
    for (const r of results) {
      if (r.status !== "fulfilled" || !r.value || !Array.isArray(r.value.links)) continue;
      for (const link of r.value.links) {
        if (!link || typeof link.url !== "string" || seen.has(link.url)) continue;
        seen.add(link.url);
        combined.push(link);
        if (combined.length >= 500) return combined;
      }
    }
    return combined;
  }

  #onHeadersReceived(details) {
    if (!this.enabled) return;
    const item = classifyMediaResponse(details);
    if (!item) return;
    const pageHost = item.pageHost || this.tabHosts.get(item.tabId) || "";
    if (
      isHostBypassedByRules(item.host, this.bypassRules) ||
      (pageHost && isHostBypassedByRules(pageHost, this.bypassRules))
    ) {
      return;
    }
    let tabMap = this.mediaByTab.get(item.tabId);
    if (!tabMap) {
      tabMap = new Map();
      this.mediaByTab.set(item.tabId, tabMap);
    }
    const key = item.dedupeKey || item.url;
    if (!tabMap.has(key) && tabMap.size >= MAX_MEDIA_PER_TAB) {
      // Prefer evicting the oldest non-manifest entry so adaptive manifests stay visible.
      let evictKey = undefined;
      for (const [k, v] of tabMap.entries()) {
        if (!v.isManifest) {
          evictKey = k;
          break;
        }
      }
      if (evictKey === undefined) {
        evictKey = tabMap.keys().next().value;
      }
      if (evictKey !== undefined) tabMap.delete(evictKey);
    }
    tabMap.set(key, item);
    this.#persistSessionMedia();
    this.#syncBadges();
    this.#notifyMediaChanged(item.tabId);
  }

  #persistSessionMedia() {
    const session = this.api.storage && this.api.storage.session;
    if (!session || !session.set) return;
    const serialized = {};
    for (const [tabId, tabMap] of this.mediaByTab.entries()) {
      serialized[String(tabId)] = [...tabMap.entries()];
    }
    void session.set({ [SESSION_MEDIA_KEY]: serialized }).catch(() => {});
  }

  async #loadSettings() {
    try {
      const stored = await this.api.storage.local.get([
        AFFLUX_STORAGE_ENABLED,
        AFFLUX_STORAGE_BYPASS,
        AFFLUX_STORAGE_BYPASS_RULES,
        AFFLUX_STORAGE_OVERLAY,
        AFFLUX_STORAGE_ALT_CLICK,
        AFFLUX_STORAGE_INTERCEPT_RULES,
      ]);
      this.enabled = stored[AFFLUX_STORAGE_ENABLED] !== false;
      this.overlayEnabled = stored[AFFLUX_STORAGE_OVERLAY] !== false;
      this.altClickEnabled = stored[AFFLUX_STORAGE_ALT_CLICK] !== false;
      this.interceptRules = normalizeInterceptRules(stored[AFFLUX_STORAGE_INTERCEPT_RULES]);
      if (Array.isArray(stored[AFFLUX_STORAGE_BYPASS_RULES])) {
        this.#setBypassFromRulesArray(stored[AFFLUX_STORAGE_BYPASS_RULES]);
      } else {
        this.#setBypassFromLegacyArray(stored[AFFLUX_STORAGE_BYPASS]);
      }
    } catch {
      // Storage unavailable: keep defaults (enabled, no bypasses).
    }
    const session = this.api.storage && this.api.storage.session;
    if (session && session.get) {
      try {
        const res = await session.get([SESSION_MEDIA_KEY]);
        const data = res && res[SESSION_MEDIA_KEY];
        if (data && typeof data === "object") {
          for (const [tabIdStr, entries] of Object.entries(data)) {
            const tabId = Number(tabIdStr);
            if (!Number.isInteger(tabId) || !Array.isArray(entries)) continue;
            const tabMap = new Map();
            for (const pair of entries) {
              if (Array.isArray(pair) && pair.length === 2 && pair[1]) {
                tabMap.set(pair[0], pair[1]);
              }
            }
            if (tabMap.size > 0) this.mediaByTab.set(tabId, tabMap);
          }
        }
      } catch {
        // Ignore session storage errors.
      }
    }
    this.#syncBadges();
  }

  // ---- interception -------------------------------------------------------

  #matchesInterceptRules(item, parsed) {
    const r = this.interceptRules;
    if (!r || (!r.mimeEnabled && !r.extEnabled)) return true;
    const mimes = r.mimeEnabled ? r.mimeTypes : [];
    const exts = r.extEnabled ? r.extensions : [];
    if (mimes.length === 0 && exts.length === 0) return true;
    const mime =
      typeof item.mime === "string"
        ? item.mime.split(";")[0].trim().toLowerCase()
        : "";
    if (
      mime &&
      mimes.some((m) => mime === m || (m.endsWith("/") && mime.startsWith(m)))
    ) {
      return true;
    }
    const urlExt = extFromPathname(parsed.pathname);
    const fileExt = extFromPathname(item.filename || "");
    if ((urlExt && exts.includes(urlExt)) || (fileExt && exts.includes(fileExt))) {
      return true;
    }
    return false;
  }

  #interceptTarget(item) {
    if (!this.enabled) return null;
    const url = item.finalUrl || item.url || "";
    let parsed;
    try {
      parsed = new URL(url);
    } catch {
      return null;
    }
    if (parsed.protocol !== "http:" && parsed.protocol !== "https:") return null;
    if (isHostBypassedByRules(parsed.hostname, this.bypassRules)) return null;
    if (!this.#matchesInterceptRules(item, parsed)) return null;
    return { url, host: parsed.hostname };
  }

  async #handToAfflux(item, target) {
    const filenameHint = (item.filename || "").split(/[\\/]/).pop() || null;
    let cookies = null;
    try {
      const jar = await this.api.cookies.getAll({ url: target.url });
      if (jar && jar.length > 0) {
        cookies = jar.map((c) => `${c.name}=${c.value}`).join("; ");
      }
    } catch {
      cookies = null;
    }
    const added = await this.bridge.addDownload({
      url: target.url,
      filename: filenameHint,
      cookies,
      referer: item.referrer || item.referrerUrl || null,
      userAgent: globalThis.navigator ? globalThis.navigator.userAgent : null,
    });
    // Subscription is best-effort here: events are a UI convenience, not part
    // of the handoff outcome.
    try {
      await this.#ensureSubscribed();
    } catch {
      this.subscribed = false;
    }
    // The add ack only means the daemon saved the request -- it has not
    // contacted the server yet. Cancelling the browser copy now would lose
    // the download entirely if the probe then fails (expired one-time link,
    // rejected request, ...). Only report success once the daemon's probe
    // has demonstrably worked (download left queued/probing).
    const affluxId = typeof added.id === "number" ? added.id : null;
    const probed =
      affluxId !== null ? await this.#waitForProbe(affluxId) : false;
    return { probed, affluxId };
  }

  // Polls GetDownload until the download leaves queued/probing (probed),
  // reaches a terminal failure, or the deadline passes. Returns the last
  // decisive state, or null on timeout.
  async #pollProbe(id, timeoutMs, intervalMs) {
    const deadline = Date.now() + timeoutMs;
    while (Date.now() < deadline) {
      try {
        // Bound each in-flight request by the remaining deadline so a slow
        // status response cannot hold the caller's deadline open past it.
        const view = await this.bridge.getDownload(
          id,
          Math.max(1, deadline - Date.now()),
        );
        if (
          view.state === "downloading" ||
          view.state === "completed" ||
          view.state === "failed" ||
          view.state === "canceled" ||
          view.state === "remote_changed"
        ) {
          return view.state;
        }
      } catch {
        // Transient NMH/daemon hiccup: keep polling until the deadline.
      }
      const remaining = deadline - Date.now();
      if (remaining <= 0) break;
      await new Promise((resolve) =>
        setTimeout(resolve, Math.min(intervalMs, remaining)),
      );
    }
    return null;
  }

  async #waitForProbe(id) {
    const state = await this.#pollProbe(id, 10000, 250);
    return state === "downloading" || state === "completed";
  }

  // After a probe timeout the browser copy proceeds, but Afflux may still
  // start the same download later (queued behind other work). Keep watching:
  // if the Afflux download ever starts, retire the browser copy then, so the
  // file is not fetched twice. Best-effort: an MV3 service worker may be
  // terminated while this polls, in which case the browser copy wins.
  async #watchAndCancelBrowserCopy(browserDownloadId, affluxId) {
    const state = await this.#pollProbe(affluxId, 5 * 60 * 1000, 1000);
    if (state === "downloading" || state === "completed") {
      await this.#retireBrowserCopy(browserDownloadId, affluxId);
    }
  }

  // Cancels the browser copy once Afflux is known to have the download,
  // without ever deleting a COMPLETED browser file that Afflux might still
  // fail on: if the browser already finished, its file is kept until the
  // Afflux download itself completes (then the duplicate is removed); an
  // Afflux failure leaves the finished browser file intact.
  async #retireBrowserCopy(browserDownloadId, affluxId) {
    let affluxState = null;
    try {
      const view = await this.bridge.getDownload(affluxId);
      affluxState = view.state;
    } catch {
      affluxState = null;
    }
    if (affluxState !== "completed") {
      let browserComplete = false;
      try {
        const found = await this.api.downloads.search({ id: browserDownloadId });
        browserComplete = !!(found && found[0] && found[0].state === "complete");
      } catch {
        browserComplete = false;
      }
      if (browserComplete) {
        const final = await this.#pollProbe(affluxId, 5 * 60 * 1000, 1000);
        if (final === "completed") {
          await this.#cancelBrowserCopy(browserDownloadId);
        }
        return;
      }
    }
    await this.#cancelBrowserCopy(browserDownloadId);
  }

  async #handleDetermining(item, suggestOnce) {
    await this.settingsReady;
    const target = this.#interceptTarget(item);
    if (!target) {
      suggestOnce({ filename: item.filename, conflictAction: "uniquify" });
      return;
    }
    let handoff = { probed: false, affluxId: null };
    try {
      handoff = await this.#handToAfflux(item, target);
    } catch {
      handoff = { probed: false, affluxId: null };
    }
    if (!handoff.probed) {
      // Probe failed or timed out: let the browser download proceed, but if
      // Afflux later starts its copy, cancel the browser one at that point.
      suggestOnce({ filename: item.filename, conflictAction: "uniquify" });
      if (handoff.affluxId !== null) {
        void this.#watchAndCancelBrowserCopy(item.id, handoff.affluxId);
      }
      return;
    }
    // Afflux has the download. Complete the suggestion contract, then cancel
    // the browser copy via downloads.cancel (suggestFilename cannot cancel
    // on Chromium) so it does not complete a second time.
    suggestOnce({ filename: item.filename, conflictAction: "uniquify" });
    await this.#retireBrowserCopy(item.id, handoff.affluxId);
  }

  async #viaOnCreated(item) {
    // On platforms with onDeterminingFilename this path is not used; the
    // guard keeps Firefox from double-handling its own fallback restart.
    if (this.api.downloads.onDeterminingFilename) return;
    await this.settingsReady;
    const target = this.#interceptTarget(item);
    if (!target) return;
    let handoff = { probed: false, affluxId: null };
    try {
      handoff = await this.#handToAfflux(item, target);
    } catch {
      handoff = { probed: false, affluxId: null };
    }
    if (!handoff.probed) {
      // Probe failed or timed out: browser download proceeds; if Afflux
      // later starts its copy, cancel the browser one at that point.
      if (handoff.affluxId !== null) {
        void this.#watchAndCancelBrowserCopy(item.id, handoff.affluxId);
      }
      return;
    }
    await this.#retireBrowserCopy(item.id, handoff.affluxId);
  }

  // Cancels the browser-side copy after a confirmed Afflux handoff. If the
  // cancel fails because the download already completed, remove the
  // duplicated file where the platform supports it (Firefox `removeFile`)
  // instead of erasing a still-running download's history entry.
  async #cancelBrowserCopy(id) {
    let cancelled = false;
    try {
      await this.api.downloads.cancel(id);
      cancelled = true;
    } catch {
      cancelled = false;
    }
    if (cancelled) {
      await this.api.downloads.erase({ id }).catch(() => {});
      return;
    }
    try {
      const found = await this.api.downloads.search({ id });
      const entry = found && found[0];
      if (entry && entry.state === "complete") {
        if (this.api.downloads.removeFile) {
          await this.api.downloads.removeFile(id).catch(() => {});
        }
        await this.api.downloads.erase({ id }).catch(() => {});
      }
    } catch {
      // Leave the browser copy alone rather than hiding a live download.
    }
  }

  // ---- daemon state cache -------------------------------------------------

  async #ensureSubscribed() {
    if (this.subscribed) return;
    await this.bridge.subscribeEvents();
    this.subscribed = true;
    await this.#refreshDownloads();
  }

  async #refreshDownloads() {
    try {
      const rows = await this.bridge.listAllDownloads();
      this.downloads = new Map(rows.map((r) => [r.id, r]));
      this.#updateBadge();
      this.#notifyPopup();
    } catch {
      // Daemon unreachable: keep the last cached view; popup shows stale data
      // with a disconnected indicator from getState's ping attempt.
    }
  }

  #onBrowserEvent(event) {
    if (!event || !event.type) return;
    switch (event.type) {
      case "added": {
        const view = event.download;
        if (view) this.downloads.set(view.id, view);
        break;
      }
      case "progress": {
        const row = this.downloads.get(event.id);
        if (row) {
          row.state = event.state ?? row.state;
          row.downloaded_bytes = event.downloaded_bytes ?? row.downloaded_bytes;
          row.total_bytes = event.total_bytes ?? row.total_bytes;
          row.speed_bps = event.speed_bps ?? row.speed_bps;
        }
        break;
      }
      case "state_changed": {
        const row = this.downloads.get(event.id);
        if (row) {
          row.state = event.state ?? row.state;
          // A null error_code is a real update (error cleared), not a missing
          // field: assign it whenever the event carries the property.
          row.error_code = "error_code" in event ? event.error_code : row.error_code;
          if (row.state !== "downloading") row.speed_bps = 0;
        }
        break;
      }
      case "completed": {
        const row = this.downloads.get(event.id);
        if (row) {
          row.state = "completed";
          row.total_bytes = event.total_bytes ?? row.total_bytes;
          row.downloaded_bytes = event.total_bytes ?? row.downloaded_bytes;
          row.speed_bps = 0;
        }
        break;
      }
      case "resync_required": {
        void this.#refreshDownloads();
        return;
      }
      default:
        return;
    }
    this.#updateBadge();
    this.#notifyPopup();
  }

  #clearTabBadgeOverride(tabId) {
    const setBadge = this.api.action && this.api.action.setBadgeText;
    if (!setBadge) return;
    const active = this.#activeDownloadCount();
    void setBadge
      .call(this.api.action, { text: active > 0 ? String(active) : "", tabId })
      .catch(() => {});
    this.badgedTabs.delete(tabId);
  }

  #activeDownloadCount() {
    let active = 0;
    for (const row of this.downloads.values()) {
      if (row.state === "downloading" || row.state === "probing") active += 1;
    }
    return active;
  }

  #syncBadges() {
    const setBadge = this.api.action && this.api.action.setBadgeText;
    if (!setBadge) return;
    const setBg = this.api.action && this.api.action.setBadgeBackgroundColor;
    const active = this.#activeDownloadCount();
    if (active > 0) {
      const text = String(active);
      void setBadge.call(this.api.action, { text }).catch(() => {});
      if (setBg) void setBg.call(this.api.action, { color: "#1a7f37" }).catch(() => {});
      for (const tabId of this.badgedTabs) {
        void setBadge.call(this.api.action, { text, tabId }).catch(() => {});
        if (setBg) void setBg.call(this.api.action, { color: "#1a7f37", tabId }).catch(() => {});
      }
      return;
    }
    void setBadge.call(this.api.action, { text: "" }).catch(() => {});
    for (const [tabId, tabMap] of this.mediaByTab.entries()) {
      if (tabMap.size > 0) {
        this.badgedTabs.add(tabId);
        void setBadge
          .call(this.api.action, { text: String(tabMap.size), tabId })
          .catch(() => {});
        if (setBg) {
          void setBg
            .call(this.api.action, { color: "#2563eb", tabId })
            .catch(() => {});
        }
      }
    }
    for (const tabId of [...this.badgedTabs]) {
      const tabMap = this.mediaByTab.get(tabId);
      if (!tabMap || tabMap.size === 0) {
        void setBadge.call(this.api.action, { text: "", tabId }).catch(() => {});
        this.badgedTabs.delete(tabId);
      }
    }
  }

  #updateBadge() {
    this.#syncBadges();
  }

  #notifyMediaChanged(tabId) {
    if (!this.api.runtime.sendMessage) return;
    void this.api.runtime
      .sendMessage({ type: "afflux:media_changed", tabId })
      .catch(() => {});
  }

  async #getCookiesForUrl(url) {
    try {
      const jar = await this.api.cookies.getAll({ url });
      if (jar && jar.length > 0) {
        return jar.map((c) => `${c.name}=${c.value}`).join("; ");
      }
    } catch {
      return null;
    }
    return null;
  }

  async #sendDirectDownload(rawUrl, filename, referer) {
    const parsed = new URL(rawUrl);
    if (parsed.protocol !== "http:" && parsed.protocol !== "https:") {
      throw new Error("Only http/https URLs are supported");
    }
    if (parsed.username || parsed.password) {
      throw new Error("URLs with embedded credentials are not allowed");
    }
    const cookies = await this.#getCookiesForUrl(parsed.href);
    return this.bridge.addDownload({
      url: parsed.href,
      filename: filename || null,
      cookies,
      referer: referer || null,
      userAgent: globalThis.navigator ? globalThis.navigator.userAgent : null,
    });
  }

  #notifyPopup() {
    if (!this.api.runtime.sendMessage) return;
    void this.api.runtime
      .sendMessage({ type: "afflux:downloads_changed" })
      .catch(() => {
        // No popup open: sendMessage rejects, which is expected.
      });
  }

  // ---- popup / content RPC ------------------------------------------------

  async #onRuntimeMessage(msg, sender) {
    if (!msg || typeof msg.type !== "string") return undefined;

    const isContentScript = !!(sender && sender.tab);
    const extPrefix =
      this.api.runtime && typeof this.api.runtime.getURL === "function"
        ? this.api.runtime.getURL("")
        : "";
    if (isContentScript) {
      if (!CONTENT_SCRIPT_ALLOWED_OPS.has(msg.type)) {
        return {
          ok: false,
          code: "forbidden",
          message: "RPC not allowed from content scripts",
        };
      }
    } else if (
      extPrefix &&
      sender &&
      typeof sender.url === "string" &&
      !sender.url.startsWith(extPrefix)
    ) {
      return {
        ok: false,
        code: "forbidden",
        message: "RPC allowed only from extension pages",
      };
    }

    await this.settingsReady;
    switch (msg.type) {
      case "afflux:getState": {
        let connected = false;
        try {
          await this.bridge.ping();
          connected = true;
          await this.#ensureSubscribed();
        } catch {
          connected = false;
          this.subscribed = false;
        }
        return {
          connected,
          enabled: this.enabled,
          overlayEnabled: this.overlayEnabled,
          altClickEnabled: this.altClickEnabled,
          bypassHosts: this.#bypassHostsArray(),
          bypassRules: this.#bypassRulesArray(),
          interceptRules: this.interceptRules,
          protocolVersion: AFFLUX_PROTOCOL_VERSION,
          extensionVersion: AFFLUX_EXTENSION_VERSION,
          downloads: [...this.downloads.values()].sort((a, b) => b.id - a.id),
        };
      }
      case "afflux:reconnect": {
        this.subscribed = false;
        this.bridge.disconnect();
        try {
          await this.bridge.ping();
          await this.#ensureSubscribed();
          return { ok: true, connected: true };
        } catch (err) {
          this.subscribed = false;
          return {
            ok: false,
            connected: false,
            message: (err && err.message) || "Native messaging host unreachable",
          };
        }
      }
      case "afflux:pauseDownload": {
        try {
          await this.bridge.pauseDownload(msg.id);
          await this.#refreshDownloads();
          return { ok: true };
        } catch (err) {
          return { ok: false, message: (err && err.message) || "Pause failed" };
        }
      }
      case "afflux:resumeDownload": {
        try {
          await this.bridge.resumeDownload(msg.id);
          await this.#refreshDownloads();
          return { ok: true };
        } catch (err) {
          return { ok: false, message: (err && err.message) || "Resume failed" };
        }
      }
      case "afflux:cancelDownload": {
        try {
          await this.bridge.cancelDownload(msg.id);
          await this.#refreshDownloads();
          return { ok: true };
        } catch (err) {
          return { ok: false, message: (err && err.message) || "Cancel failed" };
        }
      }
      case "afflux:getOptions": {
        return {
          enabled: this.enabled,
          overlayEnabled: this.overlayEnabled,
          altClickEnabled: this.altClickEnabled,
          bypassHosts: this.#bypassHostsArray(),
          bypassRules: this.#bypassRulesArray(),
          interceptRules: this.interceptRules,
          protocolVersion: AFFLUX_PROTOCOL_VERSION,
          extensionVersion: AFFLUX_EXTENSION_VERSION,
        };
      }
      case "afflux:saveOptions": {
        if (typeof msg.enabled === "boolean") this.enabled = msg.enabled;
        if (typeof msg.overlayEnabled === "boolean") this.overlayEnabled = msg.overlayEnabled;
        if (typeof msg.altClickEnabled === "boolean") this.altClickEnabled = msg.altClickEnabled;
        if (msg.interceptRules) this.interceptRules = normalizeInterceptRules(msg.interceptRules);
        await this.api.storage.local.set({
          [AFFLUX_STORAGE_ENABLED]: this.enabled,
          [AFFLUX_STORAGE_OVERLAY]: this.overlayEnabled,
          [AFFLUX_STORAGE_ALT_CLICK]: this.altClickEnabled,
          [AFFLUX_STORAGE_INTERCEPT_RULES]: this.interceptRules,
        });
        return {
          ok: true,
          enabled: this.enabled,
          overlayEnabled: this.overlayEnabled,
          altClickEnabled: this.altClickEnabled,
          interceptRules: this.interceptRules,
        };
      }
      case "afflux:getGrabbedLinks": {
        const session = this.api.storage && this.api.storage.session;
        if (!session || !session.get) return { links: [] };
        try {
          const data = await session.get([SESSION_GRABBED_KEY]);
          const entry = data && data[SESSION_GRABBED_KEY];
          if (entry && (!msg.tabId || entry.tabId === msg.tabId) && Array.isArray(entry.links)) {
            return { links: entry.links };
          }
        } catch {
          // Ignore session read error.
        }
        return { links: [] };
      }
      case "afflux:clearGrabbedLinks": {
        const session = this.api.storage && this.api.storage.session;
        if (session && session.set) {
          await session.set({ [SESSION_GRABBED_KEY]: null }).catch(() => {});
        }
        return { ok: true };
      }
      case "afflux:collectTabLinks": {
        const tabId = typeof msg.tabId === "number" ? msg.tabId : -1;
        if (tabId < 0) return { links: [] };
        const links = await this.#collectAllFrameLinks(tabId);
        return { links };
      }
      case "afflux:getLastError": {
        const session = this.api.storage && this.api.storage.session;
        if (!session || !session.get) return { error: null };
        try {
          const data = await session.get([SESSION_LAST_ERROR_KEY]);
          const err = (data && data[SESSION_LAST_ERROR_KEY]) || null;
          if (err && session.set) {
            await session.set({ [SESSION_LAST_ERROR_KEY]: null }).catch(() => {});
          }
          return { error: err };
        } catch {
          return { error: null };
        }
      }
      case "afflux:altClickLink": {
        const tabHost = hostFromUrl(sender && sender.tab && sender.tab.url);
        const frameHost = hostFromUrl(sender && sender.url);
        if (
          isHostBypassedByRules(tabHost, this.bypassRules) ||
          isHostBypassedByRules(frameHost, this.bypassRules)
        ) {
          return { ok: false, message: "Site is bypassed" };
        }
        if (!this.enabled || !this.altClickEnabled) {
          return { ok: false, message: "Alt+Click capture disabled" };
        }
        const rawUrl = typeof msg.url === "string" ? msg.url.trim() : "";
        const referer = typeof msg.referer === "string" ? msg.referer : null;
        if (!rawUrl) return { ok: false, message: "Missing URL" };
        try {
          await this.#sendDirectDownload(rawUrl, null, referer);
          try {
            await this.#ensureSubscribed();
          } catch {
            this.subscribed = false;
          }
          return { ok: true };
        } catch (err) {
          return { ok: false, message: (err && err.message) || "Afflux unavailable" };
        }
      }
      case "afflux:setEnabled": {
        this.enabled = msg.enabled !== false;
        await this.api.storage.local.set({
          [AFFLUX_STORAGE_ENABLED]: this.enabled,
        });
        return { enabled: this.enabled };
      }
      case "afflux:addBypass": {
        const host = normalizeBypassHost(msg.host);
        if (host) {
          this.bypassRules.set(host, {
            host,
            includeSubdomains: msg.includeSubdomains !== false,
          });
          await this.#persistBypass();
        }
        return {
          bypassHosts: this.#bypassHostsArray(),
          bypassRules: this.#bypassRulesArray(),
        };
      }
      case "afflux:removeBypass": {
        const host = normalizeBypassHost(msg.host);
        if (host) {
          this.bypassRules.delete(host);
          await this.#persistBypass();
        }
        return {
          bypassHosts: this.#bypassHostsArray(),
          bypassRules: this.#bypassRulesArray(),
        };
      }
      case "afflux:getContentConfig": {
        const host = typeof msg.host === "string" ? msg.host.toLowerCase() : "";
        const tabHost = hostFromUrl(sender && sender.tab && sender.tab.url);
        const frameHost = hostFromUrl(sender && sender.url);
        const bypassed =
          isHostBypassedByRules(host, this.bypassRules) ||
          isHostBypassedByRules(tabHost, this.bypassRules) ||
          isHostBypassedByRules(frameHost, this.bypassRules);
        return {
          enabled: this.enabled && this.overlayEnabled && !bypassed,
          altClickEnabled: this.enabled && this.altClickEnabled && !bypassed,
        };
      }
      case "afflux:getTabMedia": {
        const tabId = typeof msg.tabId === "number" ? msg.tabId : -1;
        const tabMap = this.mediaByTab.get(tabId);
        const items = tabMap
          ? [...tabMap.values()].sort((a, b) => b.timestamp - a.timestamp)
          : [];
        return { items };
      }
      case "afflux:clearTabMedia": {
        const tabId = typeof msg.tabId === "number" ? msg.tabId : -1;
        this.mediaByTab.delete(tabId);
        this.#persistSessionMedia();
        this.#clearTabBadgeOverride(tabId);
        this.#syncBadges();
        this.#notifyMediaChanged(tabId);
        return { items: [] };
      }
      case "afflux:sendMediaItem": {
        const url = typeof msg.url === "string" ? msg.url.trim() : "";
        if (!url) return { ok: false, code: "invalid_request", message: "Missing media URL" };
        try {
          if (msg.isManifest || isManifestUrl(url) || isYouTubeUrl(url)) {
            const cookies = await this.#getCookiesForUrl(url);
            await this.bridge.enqueueMedia({
              url,
              cookies,
              referer: msg.referer || null,
              userAgent: globalThis.navigator ? globalThis.navigator.userAgent : null,
            });
            return { ok: true, mode: "media" };
          }
          await this.#sendDirectDownload(url, msg.filename || null, msg.referer || null);
          try {
            await this.#ensureSubscribed();
          } catch {
            this.subscribed = false;
          }
          return { ok: true, mode: "download" };
        } catch (err) {
          return {
            ok: false,
            code: (err && err.code) || "internal",
            message: (err && err.message) || "Failed to send media to Afflux",
          };
        }
      }
      case "afflux:enqueueOverlayVideo": {
        const pageUrl = typeof msg.pageUrl === "string" ? msg.pageUrl.trim() : "";
        const src = typeof msg.src === "string" ? msg.src.trim() : "";
        const isVirtualSrc =
          !src || src.startsWith("blob:") || src.startsWith("mediasource:");
        try {
          if (!isVirtualSrc && isManifestUrl(src)) {
            const cookies = await this.#getCookiesForUrl(src);
            await this.bridge.enqueueMedia({
              url: src,
              cookies,
              referer: pageUrl || null,
              userAgent: globalThis.navigator ? globalThis.navigator.userAgent : null,
            });
            return { ok: true, mode: "media" };
          }
          if (isVirtualSrc || isYouTubeUrl(pageUrl)) {
            const target = pageUrl;
            const parsed = new URL(target);
            if (parsed.protocol !== "http:" && parsed.protocol !== "https:") {
              return { ok: false, message: "Unsupported video URL" };
            }
            await this.bridge.enqueueMedia({
              url: parsed.href,
              referer: pageUrl || null,
              userAgent: globalThis.navigator ? globalThis.navigator.userAgent : null,
            });
            return { ok: true, mode: "media" };
          }
          await this.#sendDirectDownload(src, null, pageUrl || null);
          try {
            await this.#ensureSubscribed();
          } catch {
            this.subscribed = false;
          }
          return { ok: true, mode: "download" };
        } catch (err) {
          return {
            ok: false,
            code: (err && err.code) || "internal",
            message: (err && err.message) || "Failed to send video to Afflux",
          };
        }
      }
      case "afflux:sendBatchLinks": {
        const rawLinks = Array.isArray(msg.links) ? msg.links : [];
        const skippedLimit = Math.max(0, rawLinks.length - MAX_BATCH_LINKS);
        const links = rawLinks.slice(0, MAX_BATCH_LINKS);
        const referer = typeof msg.referer === "string" ? msg.referer : null;
        let queued = 0;
        let failed = 0;
        let skippedManifests = 0;
        for (const item of links) {
          const rawUrl = typeof item === "string" ? item : item && item.url;
          const filename = item && typeof item === "object" ? item.filename || null : null;
          if (!rawUrl || typeof rawUrl !== "string") {
            failed += 1;
            continue;
          }
          if (isManifestUrl(rawUrl)) {
            skippedManifests += 1;
            continue;
          }
          try {
            await this.#sendDirectDownload(rawUrl, filename, referer);
            queued += 1;
          } catch {
            failed += 1;
          }
        }
        try {
          await this.#ensureSubscribed();
        } catch {
          this.subscribed = false;
        }
        return {
          ok: queued > 0,
          queued,
          failed,
          skippedLimit,
          skippedManifests,
        };
      }
      case "afflux:enqueueMedia": {
        const url = typeof msg.url === "string" ? msg.url.trim() : "";
        if (!url) return { ok: false, code: "invalid_request", message: "Missing page URL" };
        try {
          const parsed = new URL(url);
          if (parsed.protocol !== "http:" && parsed.protocol !== "https:") {
            return { ok: false, code: "invalid_request", message: "Only http/https URLs are supported" };
          }
          await this.bridge.enqueueMedia({
            url: parsed.href,
            referer: msg.referer || null,
            userAgent: globalThis.navigator ? globalThis.navigator.userAgent : null,
          });
          return { ok: true };
        } catch (err) {
          return {
            ok: false,
            code: (err && err.code) || "internal",
            message: (err && err.message) || "Failed to send page to Afflux",
          };
        }
      }
      default:
        return undefined;
    }
  }
}

globalThis.AffluxBackground = new AffluxBackgroundImpl();
globalThis.AffluxClassifyMedia = classifyMediaResponse;
globalThis.AffluxIsHostMatchedByRule = isHostMatchedByRule;
