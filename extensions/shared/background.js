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
      if (AFFLUX_STORAGE_BYPASS in changes) {
        this.bypassHosts = new Set(changes[AFFLUX_STORAGE_BYPASS].newValue || []);
      }
    });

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

    api.runtime.onMessage.addListener((msg, _sender, sendResponse) => {
      void this.#onRuntimeMessage(msg).then(sendResponse);
      return true;
    });
  }

  async #loadSettings() {
    try {
      const stored = await this.api.storage.local.get([
        AFFLUX_STORAGE_ENABLED,
        AFFLUX_STORAGE_BYPASS,
      ]);
      this.enabled = stored[AFFLUX_STORAGE_ENABLED] !== false;
      this.bypassHosts = new Set(
        Array.isArray(stored[AFFLUX_STORAGE_BYPASS])
          ? stored[AFFLUX_STORAGE_BYPASS]
          : [],
      );
    } catch {
      // Storage unavailable: keep defaults (enabled, no bypasses).
    }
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
