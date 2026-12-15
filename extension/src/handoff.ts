export type HandoffState =
  | "BrowserOwned"
  | "IntentRecorded"
  | "PausedVerified"
  | "AppProvisional"
  | "AppCommitted"
  | "ReconciledBrowser";

export interface CaptureCandidate {
  downloadId: number;
  url: string;
  method: string;
  incognito: boolean;
  filename?: string;
  referrer?: string;
}

export interface HandoffRecord {
  handoffId: string;
  browserDownloadId: number;
  url: string;
  state: HandoffState;
  createdAtMs: number;
}

/**
 * Evaluates P0-06 capture eligibility before pausing the browser download.
 * Never captures POST, blob:, data:, file:, javascript:, or incognito by default.
 */
export function isCaptureEligible(
  candidate: CaptureCandidate,
  allowIncognito = false,
): { eligible: true } | { eligible: false; reason: string } {
  if (candidate.incognito && !allowIncognito) {
    return { eligible: false, reason: "private browsing capture disabled" };
  }
  const method = candidate.method.toUpperCase();
  if (method !== "GET" && method !== "HEAD") {
    return { eligible: false, reason: `unsupported HTTP method: ${method}` };
  }
  let parsed: URL;
  try {
    parsed = new URL(candidate.url);
  } catch {
    return { eligible: false, reason: "invalid URL" };
  }
  if (parsed.protocol !== "http:" && parsed.protocol !== "https:") {
    return { eligible: false, reason: `unsupported URL scheme: ${parsed.protocol}` };
  }
  return { eligible: true };
}

export interface NativeHandoffResult {
  accepted: boolean;
  reason?: string;
}

export interface BrowserDownloadAdapter {
  pause(downloadId: number): Promise<boolean>;
  resume(downloadId: number): Promise<void>;
  cancel(downloadId: number): Promise<boolean>;
  isCompleted(downloadId: number): Promise<boolean>;
  saveIntent(record: HandoffRecord): Promise<void>;
  removeIntent(handoffId: string): Promise<void>;
  sendToNativeHost(
    handoffId: string,
    candidate: CaptureCandidate,
    timeoutMs: number,
  ): Promise<NativeHandoffResult>;
}

/**
 * Executes the P0-05 / ADR-0007 handoff state machine, prioritizing user download survival.
 */
export async function executeHandoff(
  adapter: BrowserDownloadAdapter,
  candidate: CaptureCandidate,
  handoffId: string,
  timeoutMs = 10_000,
): Promise<{ owner: "afflux" | "browser"; state: HandoffState; reason?: string }> {
  const eligibility = isCaptureEligible(candidate);
  if (!eligibility.eligible) {
    return { owner: "browser", state: "BrowserOwned", reason: eligibility.reason };
  }

  const record: HandoffRecord = {
    handoffId,
    browserDownloadId: candidate.downloadId,
    url: candidate.url,
    state: "IntentRecorded",
    createdAtMs: Date.now(),
  };
  await adapter.saveIntent(record);

  const paused = await adapter.pause(candidate.downloadId);
  if (!paused) {
    await adapter.removeIntent(handoffId);
    return {
      owner: "browser",
      state: "ReconciledBrowser",
      reason: "browser download could not be paused (may already be finished)",
    };
  }
  record.state = "PausedVerified";
  await adapter.saveIntent(record);

  let result: NativeHandoffResult;
  try {
    result = await adapter.sendToNativeHost(handoffId, candidate, timeoutMs);
  } catch (err) {
    result = { accepted: false, reason: String(err) };
  }

  if (!result.accepted) {
    if (!(await adapter.isCompleted(candidate.downloadId))) {
      await adapter.resume(candidate.downloadId);
    }
    await adapter.removeIntent(handoffId);
    return {
      owner: "browser",
      state: "ReconciledBrowser",
      reason: result.reason ?? "native host rejected or timed out",
    };
  }

  record.state = "AppProvisional";
  await adapter.saveIntent(record);

  const cancelled = await adapter.cancel(candidate.downloadId);
  if (!cancelled && (await adapter.isCompleted(candidate.downloadId))) {
    // Browser already completed before cancellation took effect; expose reconciled ownership.
    await adapter.removeIntent(handoffId);
    return {
      owner: "browser",
      state: "ReconciledBrowser",
      reason: "browser download finished before cancel completed",
    };
  }

  record.state = "AppCommitted";
  await adapter.removeIntent(handoffId);
  return { owner: "afflux", state: "AppCommitted" };
}
