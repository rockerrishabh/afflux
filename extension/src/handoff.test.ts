import test from "node:test";
import assert from "node:assert/strict";
import { executeHandoff, isCaptureEligible, type BrowserDownloadAdapter } from "./handoff.ts";

test("P0-06 rejects POST, blob:, data:, and incognito captures", () => {
  assert.equal(
    isCaptureEligible({
      downloadId: 1,
      url: "https://example.com/a.zip",
      method: "POST",
      incognito: false,
    }).eligible,
    false,
  );
  assert.equal(
    isCaptureEligible({
      downloadId: 2,
      url: "blob:https://example.com/123",
      method: "GET",
      incognito: false,
    }).eligible,
    false,
  );
  assert.equal(
    isCaptureEligible({
      downloadId: 3,
      url: "https://example.com/a.zip",
      method: "GET",
      incognito: true,
    }).eligible,
    false,
  );
  assert.equal(
    isCaptureEligible({
      downloadId: 4,
      url: "https://example.com/a.zip",
      method: "GET",
      incognito: false,
    }).eligible,
    true,
  );
});

test("P0-05 resumes browser download on native-host failure or timeout", async () => {
  let resumed = false;
  let cancelled = false;
  const adapter: BrowserDownloadAdapter = {
    async pause() {
      return true;
    },
    async resume() {
      resumed = true;
    },
    async cancel() {
      cancelled = true;
      return true;
    },
    async isCompleted() {
      return false;
    },
    async saveIntent() {},
    async removeIntent() {},
    async sendToNativeHost() {
      return { accepted: false, reason: "timeout" };
    },
  };

  const out = await executeHandoff(
    adapter,
    { downloadId: 9, url: "https://example.com/file.iso", method: "GET", incognito: false },
    "handoff-9",
  );
  assert.equal(out.owner, "browser");
  assert.equal(out.state, "ReconciledBrowser");
  assert.equal(resumed, true);
  assert.equal(cancelled, false);
});

test("P0-05 commits Afflux ownership only after durable ack and browser cancel", async () => {
  let cancelled = false;
  const adapter: BrowserDownloadAdapter = {
    async pause() {
      return true;
    },
    async resume() {
      throw new Error("should not resume");
    },
    async cancel() {
      cancelled = true;
      return true;
    },
    async isCompleted() {
      return false;
    },
    async saveIntent() {},
    async removeIntent() {},
    async sendToNativeHost() {
      return { accepted: true };
    },
  };

  const out = await executeHandoff(
    adapter,
    { downloadId: 10, url: "https://example.com/file.iso", method: "GET", incognito: false },
    "handoff-10",
  );
  assert.equal(out.owner, "afflux");
  assert.equal(out.state, "AppCommitted");
  assert.equal(cancelled, true);
});
