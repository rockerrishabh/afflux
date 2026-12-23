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

class AffluxBackgroundImpl {
  api = null;
  bridge = null;
  enabled = true;
  bypassHosts = new Set();
  downloads = new Map();
  subscribed = false;

  async init(api) {
    this.api = api;
    this.bridge = new AffluxNativeBridge(api);

    const stored = await api.storage.local.get([
      AFFLUX_STORAGE_ENABLED,
      AFFLUX_STORAGE_BYPASS,
    ]);
    this.enabled = stored[AFFLUX_STORAGE_ENABLED] !== false;
    this.bypassHosts = new Set(
      Array.isArray(stored[AFFLUX_STORAGE_BYPASS])
        ? stored[AFFLUX_STORAGE_BYPASS]
        : [],
    );

    api.storage.onChanged.addListener((changes, area) => {
      if (area !== "local") return;
      if (AFFLUX_STORAGE_ENABLED in changes) {
        this.enabled = changes[AFFLUX_STORAGE_ENABLED].newValue !== false;
      }
      if (AFFLUX_STORAGE_BYPASS in changes) {
        this.bypassHosts = new Set(changes[AFFLUX_STORAGE_BYPASS].newValue || []);
      }
    });

    this.bridge.onEvent((event) => this.#onBrowserEvent(event));

    const downloads = api.downloads;
    if (downloads && downloads.onDeterminingFilename) {
      // Chromium: suggestFilename is called from #viaDeterminingFilename.
      downloads.onDeterminingFilename.addListener((item, suggestFilename) => {
        this.#viaDeterminingFilename(item, suggestFilename);
      });
    }
    if (downloads && downloads.onCreated) {
      // Firefox (no determining-filename hook): cancel-then-restart fallback.
      downloads.onCreated.addListener((item) => {
        void this.#viaOnCreated(item);
      });
    }

    api.runtime.onMessage.addListener((msg, _sender, sendResponse) => {
      void this.#onRuntimeMessage(msg).then(sendResponse);
      return true;
    });
  }

  // ---- interception -------------------------------------------------------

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
    if (this.bypassHosts.has(parsed.hostname)) return null;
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
    await this.bridge.addDownload({
      url: target.url,
      filename: filenameHint,
      cookies,
      referer: item.referrer || item.referrerUrl || null,
      userAgent: globalThis.navigator ? globalThis.navigator.userAgent : null,
    });
    // Subscription is best-effort here: the addDownload ack above is the
    // success criterion. A failed subscribe must not fall through to the
    // browser copy and duplicate the download.
    try {
      await this.#ensureSubscribed();
    } catch {
      this.subscribed = false;
    }
  }

  async #viaDeterminingFilename(item, suggestFilename) {
    const target = this.#interceptTarget(item);
    if (!target) return; // default browser behaviour
    try {
      await this.#handToAfflux(item, target);
      // Afflux has the download; cancel the browser's copy instead of
      // letting it complete a second time.
      suggestFilename({ cancel: true });
    } catch {
      suggestFilename({
        filename: item.filename,
        conflictAction: "uniquify",
      });
    }
  }

  async #viaOnCreated(item) {
    // On platforms with onDeterminingFilename this path is not used; the
    // guard keeps Firefox from double-handling its own fallback restart.
    if (this.api.downloads.onDeterminingFilename) return;
    const target = this.#interceptTarget(item);
    if (!target) return;
    try {
      await this.#handToAfflux(item, target);
    } catch {
      return; // Handoff failed before any cancel: browser download proceeds.
    }
    await this.api.downloads.cancel(item.id).catch(() => {});
    await this.api.downloads.erase({ id: item.id }).catch(() => {});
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
          row.error_code = event.error_code ?? row.error_code;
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

  #updateBadge() {
    const setBadge = this.api.action && this.api.action.setBadgeText;
    if (!setBadge) return;
    let active = 0;
    for (const row of this.downloads.values()) {
      if (row.state === "downloading" || row.state === "probing") active += 1;
    }
    void setBadge
      .call(this.api.action, { text: active > 0 ? String(active) : "" })
      .catch(() => {});
  }

  #notifyPopup() {
    if (!this.api.runtime.sendMessage) return;
    void this.api.runtime
      .sendMessage({ type: "afflux:downloads_changed" })
      .catch(() => {
        // No popup open: sendMessage rejects, which is expected.
      });
  }

  // ---- popup RPC ----------------------------------------------------------

  async #onRuntimeMessage(msg) {
    if (!msg || typeof msg.type !== "string") return undefined;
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
          bypassHosts: [...this.bypassHosts],
          downloads: [...this.downloads.values()].sort((a, b) => b.id - a.id),
        };
      }
      case "afflux:setEnabled": {
        this.enabled = msg.enabled !== false;
        await this.api.storage.local.set({
          [AFFLUX_STORAGE_ENABLED]: this.enabled,
        });
        return { enabled: this.enabled };
      }
      case "afflux:addBypass": {
        if (msg.host) {
          this.bypassHosts.add(msg.host);
          await this.api.storage.local.set({
            [AFFLUX_STORAGE_BYPASS]: [...this.bypassHosts],
          });
        }
        return { bypassHosts: [...this.bypassHosts] };
      }
      case "afflux:removeBypass": {
        this.bypassHosts.delete(msg.host);
        await this.api.storage.local.set({
          [AFFLUX_STORAGE_BYPASS]: [...this.bypassHosts],
        });
        return { bypassHosts: [...this.bypassHosts] };
      }
      default:
        return undefined;
    }
  }
}

globalThis.AffluxBackground = new AffluxBackgroundImpl();
