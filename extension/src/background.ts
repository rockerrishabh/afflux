import { executeHandoff, type BrowserDownloadAdapter, type HandoffRecord } from "./handoff.js";

const HOST_NAME = "dev.afflux.host";
const HANDOFF_STORAGE_KEY = "afflux_pending_handoffs";

interface ExtDownloadItem {
  id: number;
  url: string;
  filename?: string;
  referrer?: string;
  incognito?: boolean;
  state?: string;
}

interface ExtApi {
  runtime: {
    sendNativeMessage(host: string, message: unknown): Promise<unknown>;
    onInstalled?: { addListener(cb: () => void): void };
    onStartup?: { addListener(cb: () => void): void };
  };
  action?: {
    onClicked: { addListener(cb: () => void): void };
  };
  storage: {
    local: {
      get(key: string): Promise<Record<string, unknown>>;
      set(items: Record<string, unknown>): Promise<void>;
    };
  };
  downloads: {
    pause(id: number): Promise<void>;
    resume(id: number): Promise<void>;
    cancel(id: number): Promise<void>;
    search(query: { id?: number }): Promise<ExtDownloadItem[]>;
    onCreated: { addListener(cb: (item: ExtDownloadItem) => void): void };
  };
}

const ext =
  (globalThis as unknown as { browser?: ExtApi; chrome?: ExtApi }).browser ??
  (globalThis as unknown as { chrome: ExtApi }).chrome;

async function loadIntents(): Promise<Record<string, HandoffRecord>> {
  const data = await ext.storage.local.get(HANDOFF_STORAGE_KEY);
  return (data[HANDOFF_STORAGE_KEY] as Record<string, HandoffRecord> | undefined) ?? {};
}

async function saveIntents(map: Record<string, HandoffRecord>): Promise<void> {
  await ext.storage.local.set({ [HANDOFF_STORAGE_KEY]: map });
}

async function reconcilePendingHandoffs(): Promise<void> {
  const map = await loadIntents();
  for (const [handoffId, rec] of Object.entries(map)) {
    const [item] = await ext.downloads.search({ id: rec.browserDownloadId });
    if (item && item.state === "interrupted") {
      try {
        await ext.downloads.resume(rec.browserDownloadId);
      } catch (err) {
        console.warn("[Afflux] Could not resume dangling download", rec.browserDownloadId, err);
      }
    }
    delete map[handoffId];
  }
  await saveIntents(map);
}

async function pingNativeHost(): Promise<void> {
  try {
    const reply = await ext.runtime.sendNativeMessage(HOST_NAME, { type: "ping" });
    console.log("[Afflux] Native host reply:", reply);
  } catch (err) {
    console.error("[Afflux] Native host error:", err);
  }
}

const adapter: BrowserDownloadAdapter = {
  async pause(downloadId) {
    try {
      await ext.downloads.pause(downloadId);
      return true;
    } catch {
      return false;
    }
  },
  async resume(downloadId) {
    await ext.downloads.resume(downloadId);
  },
  async cancel(downloadId) {
    try {
      await ext.downloads.cancel(downloadId);
      return true;
    } catch {
      return false;
    }
  },
  async isCompleted(downloadId) {
    const [item] = await ext.downloads.search({ id: downloadId });
    return item?.state === "complete";
  },
  async saveIntent(record) {
    const map = await loadIntents();
    map[record.handoffId] = record;
    await saveIntents(map);
  },
  async removeIntent(handoffId) {
    const map = await loadIntents();
    delete map[handoffId];
    await saveIntents(map);
  },
  async sendToNativeHost(handoffId, candidate, timeoutMs) {
    const controller = new AbortController();
    const timer = setTimeout(() => controller.abort(), timeoutMs);
    try {
      const reply = (await Promise.race([
        ext.runtime.sendNativeMessage(HOST_NAME, {
          type: "capture",
          handoff_id: handoffId,
          url: candidate.url,
          method: candidate.method,
          filename: candidate.filename ?? null,
          referrer: candidate.referrer ?? null,
          user_agent: navigator.userAgent,
        }),
        new Promise<never>((_, reject) => {
          controller.signal.addEventListener("abort", () =>
            reject(new Error("native-host timeout")),
          );
        }),
      ])) as { type?: string; reason?: string };

      if (reply?.type === "accepted") {
        return { accepted: true };
      }
      return { accepted: false, reason: reply?.reason ?? "rejected by native host" };
    } finally {
      clearTimeout(timer);
    }
  },
};

ext.runtime.onInstalled?.addListener(() => {
  void reconcilePendingHandoffs();
  void pingNativeHost();
});

ext.runtime.onStartup?.addListener(() => {
  void reconcilePendingHandoffs();
  void pingNativeHost();
});

ext.action?.onClicked.addListener(() => {
  void pingNativeHost();
});

ext.downloads.onCreated.addListener((item) => {
  // The downloads API does not expose the HTTP method, so captures assume GET.
  // POST downloads cannot be distinguished here yet (Phase 3 eligibility work);
  // Afflux durably records accepted jobs before the browser copy is cancelled.
  const handoffId = `ext-${item.id}-${Date.now()}`;
  void executeHandoff(
    adapter,
    {
      downloadId: item.id,
      url: item.url,
      method: "GET",
      incognito: Boolean(item.incognito),
      filename: item.filename,
      referrer: item.referrer,
    },
    handoffId,
  ).then((outcome) => {
    console.log("[Afflux] Handoff outcome:", outcome);
  });
});
