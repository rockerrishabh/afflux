// AffluxNativeBridge: persistent Native Messaging port to the `io.afflux.nmh`
// host, speaking the afflux-ipc Envelope JSON the NMH relay accepts
// (crates/ipc/src/protocol.rs, apps/nmh/src/main.rs).
//
// Wire shape (serde internally-tagged enums):
//   request:  {"kind":"request","v":5,"id":N,"command":{"op":"add_download",...fields}}
//   response: {"kind":"response","v":5,"id":N,"payload":{"status":"download_list",...}}
//   event:    {"kind":"event","v":5,"event":{"type":"progress",...}}  (BrowserEvent)
"use strict";

const AFFLUX_PROTOCOL_VERSION = 8;
const AFFLUX_NMH_HOST = "io.afflux.nmh";
const AFFLUX_EXTENSION_VERSION = "0.4.0";

class AffluxNativeBridge {
  constructor(api) {
    this.api = api;
    this.port = null;
    this.ready = null;
    this.nextId = 1;
    this.pending = new Map();
    this.eventListeners = new Set();
    this.disconnectListeners = new Set();
  }

  onEvent(listener) {
    this.eventListeners.add(listener);
    return () => this.eventListeners.delete(listener);
  }

  onDisconnect(listener) {
    this.disconnectListeners.add(listener);
    return () => this.disconnectListeners.delete(listener);
  }

  get connected() {
    return this.port !== null;
  }

  connect() {
    if (this.port) return this.ready;
    const port = this.api.runtime.connectNative(AFFLUX_NMH_HOST);
    this.port = port;
    port.onMessage.addListener((msg) => {
      if (this.port === port) this.#onMessage(msg);
    });
    port.onDisconnect.addListener(() => {
      // Guard against a stale port's disconnect clearing a newer connection.
      if (this.port === port) this.#onDisconnect();
    });
    this.ready = this.#handshake().catch((err) => {
      // A failed handshake must not poison later retries: tear this port
      // down (identity-guarded) so the next connect() starts fresh.
      if (this.port === port) {
        this.port = null;
        this.ready = null;
        try {
          port.disconnect();
        } catch {
          // Already gone.
        }
      }
      throw err;
    });
    return this.ready;
  }

  async #handshake() {
    await this.#request(
      {
        op: "handshake",
        protocol_version: AFFLUX_PROTOCOL_VERSION,
        client: "nmh",
        client_version: AFFLUX_EXTENSION_VERSION,
      },
      10000,
    );
  }

  #onMessage(msg) {
    if (!msg || msg.kind === "event") {
      for (const listener of this.eventListeners) {
        try {
          listener(msg && msg.event);
        } catch {
          // A broken listener must not take down the bridge.
        }
      }
      return;
    }
    if (msg.kind !== "response") return;
    const entry = this.pending.get(msg.id);
    if (!entry) return;
    this.pending.delete(msg.id);
    clearTimeout(entry.timer);
    const payload = msg.payload || {};
    if (payload.status === "error") {
      const err = new Error(payload.message || "Afflux daemon error");
      err.code = payload.code || (payload.error && payload.error.code) || "internal";
      entry.reject(err);
    } else {
      entry.resolve(payload);
    }
  }

  #onDisconnect() {
    this.port = null;
    this.ready = null;
    for (const listener of this.disconnectListeners) {
      try {
        listener();
      } catch {
        // A broken listener must not block cleanup.
      }
    }
    const err = new Error("Afflux native messaging port disconnected");
    err.code = "disconnected";
    for (const entry of this.pending.values()) {
      clearTimeout(entry.timer);
      entry.reject(err);
    }
    this.pending.clear();
  }

  #request(command, timeoutMs) {
    if (!this.port) return Promise.reject(new Error("bridge not connected"));
    const id = this.nextId++;
    const port = this.port;
    return new Promise((resolve, reject) => {
      const timer = setTimeout(() => {
        this.pending.delete(id);
        const err = new Error("Afflux request timed out");
        err.code = "timeout";
        reject(err);
      }, timeoutMs);
      this.pending.set(id, { resolve, reject, timer });
      try {
        port.postMessage({
          kind: "request",
          v: AFFLUX_PROTOCOL_VERSION,
          id,
          command,
        });
      } catch (e) {
        this.pending.delete(id);
        clearTimeout(timer);
        reject(e);
      }
    });
  }

  async request(command, timeoutMs = 15000) {
    await this.connect();
    return this.#request(command, timeoutMs);
  }

  ping() {
    return this.request({ op: "ping" }, 5000);
  }

  subscribeEvents() {
    return this.request({ op: "subscribe_events" }, 5000);
  }

  addDownload({ url, filename, cookies, referer, userAgent }) {
    return this.request({
      op: "add_download",
      url,
      filename: filename ?? null,
      headers: {},
      cookies: cookies ?? null,
      referer: referer ?? null,
      user_agent: userAgent ?? null,
    });
  }

  // yt-dlp metadata extraction can take up to YT_DLP_TIMEOUT (60s) on cold
  // Windows start + EJS challenge, plus queue wait; keep timeout well above it.
  enqueueMedia({ url, cookies, referer, userAgent }, timeoutMs = 90000) {
    return this.request({
      op: "enqueue_media",
      url,
      cookies: cookies ?? null,
      referer: referer ?? null,
      user_agent: userAgent ?? null,
    }, timeoutMs);
  }

  getDownload(id, timeoutMs = 15000) {
    return this.request({ op: "get_download", id }, timeoutMs);
  }

  #assertDownloadId(id) {
    const n = Number(id);
    if (!Number.isSafeInteger(n) || n <= 0) {
      throw new Error("Invalid download id");
    }
    return n;
  }

  pauseDownload(id) {
    return this.request({ op: "pause_download", id: this.#assertDownloadId(id) }, 10000);
  }

  resumeDownload(id) {
    return this.request({ op: "resume_download", id: this.#assertDownloadId(id) }, 10000);
  }

  cancelDownload(id) {
    return this.request({ op: "cancel_download", id: this.#assertDownloadId(id) }, 10000);
  }

  disconnect() {
    const port = this.port;
    if (!port) return;
    try {
      port.disconnect();
    } catch {
      // Already gone.
    }
    if (this.port === port) {
      this.#onDisconnect();
    }
  }

  async listAllDownloads(pageLimit = 50, maxItems = 500) {
    const all = [];
    let cursor = null;
    for (;;) {
      const page = await this.request({
        op: "list_downloads",
        cursor,
        limit: pageLimit,
        filter: null,
      });
      const rows = page.downloads || [];
      all.push(...rows);
      cursor = page.next_cursor ?? null;
      if (!cursor || all.length >= maxItems) return all.slice(0, maxItems);
    }
  }
}

globalThis.AffluxNativeBridge = AffluxNativeBridge;
globalThis.AFFLUX_PROTOCOL_VERSION = AFFLUX_PROTOCOL_VERSION;
globalThis.AFFLUX_EXTENSION_VERSION = AFFLUX_EXTENSION_VERSION;
