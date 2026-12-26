// Offline tests for the extension bridge/background logic against fake
// Native Messaging ports. Run with: node extensions/tests/run.mjs
// (No browser or daemon required; wire shapes mirror crates/ipc + apps/nmh.)
import { readFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import vm from "node:vm";
import assert from "node:assert/strict";

const here = dirname(fileURLToPath(import.meta.url));
const shared = (name) => readFileSync(join(here, "..", "shared", name), "utf8");

function freshSandbox() {
  const sandbox = {
    console,
    setTimeout,
    clearTimeout,
    Map,
    Set,
    Promise,
    Error,
    URL,
    navigator: { userAgent: "TestUA/1.0" },
  };
  sandbox.globalThis = sandbox;
  vm.createContext(sandbox);
  return sandbox;
}

// ---------------------------------------------------------------- bridge ---

async function testBridgeWire() {
  const sent = [];
  let messageListener = null;
  const page1 = [{ id: 1, host: "example.com", filename: "a.bin", state: "downloading", total_bytes: 10, downloaded_bytes: 5, speed_bps: 100, error_code: null }];
  const page2 = [{ id: 2, host: "example.org", filename: "b.bin", state: "queued", total_bytes: null, downloaded_bytes: 0, speed_bps: 0, error_code: null }];
  const fakePort = {
    onMessage: { addListener: (fn) => { messageListener = fn; } },
    onDisconnect: { addListener: () => {} },
    postMessage: (msg) => {
      sent.push(JSON.parse(JSON.stringify(msg)));
      const respond = (payload) => setTimeout(() => messageListener({ kind: "response", v: 8, id: msg.id, payload }), 0);
      const cmd = msg.command || {};
      switch (cmd.op) {
        case "handshake":
          assert.equal(msg.kind, "request");
          assert.equal(msg.v, 8);
          assert.equal(cmd.protocol_version, 8);
          assert.equal(cmd.client, "nmh");
          respond({ status: "handshake", protocol_version: 8, daemon_version: "0.3.0" });
          break;
        case "add_download":
          assert.equal(cmd.url, "https://example.com/a.bin?token=SECRET");
          assert.equal(cmd.filename, "a.bin");
          assert.equal(cmd.cookies, "sid=abc");
          respond({ status: "download", ...page1[0] });
          break;
        case "enqueue_media":
          assert.equal(cmd.url, "https://www.youtube.com/watch?v=dQw4w9WgXcQ");
          assert.equal("output_dir" in cmd, false);
          assert.equal("overwrite_mode" in cmd, false);
          assert.equal("post_action" in cmd, false);
          respond({ status: "error", code: "extractor_unavailable", message: "Media extractor is not installed on this device" });
          break;
        case "list_downloads":
          if (cmd.cursor === null) respond({ status: "download_list", downloads: page1, next_cursor: 1 });
          else if (cmd.cursor === 1) respond({ status: "download_list", downloads: page2, next_cursor: null });
          else respond({ status: "error", code: "invalid_request", message: "bad cursor" });
          break;
        case "ping":
          respond({ status: "pong" });
          break;
        case "pause_download":
        case "resume_download":
        case "cancel_download":
          assert.equal(typeof cmd.id, "number");
          respond({ status: "ok" });
          break;
        default:
          respond({ status: "error", code: "forbidden", message: "nope" });
      }
    },
  };
  const fakeApi = { runtime: { connectNative: (name) => { assert.equal(name, "io.afflux.nmh"); return fakePort; } } };
  const sandbox = freshSandbox();
  vm.runInContext(shared("bridge.js"), sandbox);
  const bridge = new sandbox.AffluxNativeBridge(fakeApi);
  const events = [];
  bridge.onEvent((e) => events.push(e));

  const added = await bridge.addDownload({ url: "https://example.com/a.bin?token=SECRET", filename: "a.bin", cookies: "sid=abc", referer: null, userAgent: "TestUA" });
  assert.equal(added.status, "download");
  assert.equal(added.id, 1);

  const all = await bridge.listAllDownloads(50, 500);
  assert.equal(JSON.stringify(all.map((r) => r.id)), JSON.stringify([1, 2]));

  assert.equal((await bridge.ping()).status, "pong");

  messageListener({ kind: "event", v: 8, event: { type: "completed", id: 1, total_bytes: 10 } });
  assert.equal(
    JSON.stringify(events),
    JSON.stringify([{ type: "completed", id: 1, total_bytes: 10 }]),
  );

  await assert.rejects(
    bridge.enqueueMedia({ url: "https://www.youtube.com/watch?v=dQw4w9WgXcQ", referer: null, userAgent: "TestUA" }),
    /not installed/,
  );

  assert.equal((await bridge.pauseDownload(7)).status, "ok");
  assert.equal((await bridge.resumeDownload(7)).status, "ok");
  assert.equal((await bridge.cancelDownload(7)).status, "ok");
  assert.throws(() => bridge.pauseDownload(0), /Invalid download id/);
  assert.throws(() => bridge.cancelDownload("bad"), /Invalid download id/);

  await assert.rejects(bridge.request({ op: "shutdown" }), /nope/);
  console.log("bridge wire/pagination/error: ok");
}

async function testBridgeHandshakeRecovery() {
  function makePort(behavior) {
    const port = {
      msgFn: null,
      discFn: null,
      disconnected: false,
      onMessage: { addListener: (fn) => { port.msgFn = fn; } },
      onDisconnect: { addListener: (fn) => { port.discFn = fn; } },
      disconnect: () => { port.disconnected = true; },
      postMessage: (msg) => {
        const respond = (payload) => setTimeout(() => port.msgFn({ kind: "response", v: 8, id: msg.id, payload }), 0);
        if (msg.command.op === "handshake") {
          if (behavior === "fail") respond({ status: "error", code: "version_mismatch", message: "Protocol version mismatch" });
          else respond({ status: "handshake", protocol_version: 8, daemon_version: "0.3.0" });
        } else if (msg.command.op === "ping") {
          respond({ status: "pong" });
        } else {
          respond({ status: "error", code: "internal", message: "unexpected" });
        }
      },
    };
    return port;
  }
  let behavior = "fail";
  let connectCount = 0;
  const fakeApi = { runtime: { connectNative: () => { connectCount += 1; return makePort(behavior); } } };
  const sandbox = freshSandbox();
  vm.runInContext(shared("bridge.js"), sandbox);
  const bridge = new sandbox.AffluxNativeBridge(fakeApi);
  let disconnects = 0;
  bridge.onDisconnect(() => { disconnects += 1; });

  await assert.rejects(bridge.ping(), /Protocol version mismatch/);
  assert.equal(bridge.port, null, "port cleared after handshake failure");
  assert.equal(bridge.ready, null, "ready promise cleared after handshake failure");

  behavior = "ok";
  assert.equal((await bridge.ping()).status, "pong");
  assert.equal(connectCount, 2, "fresh port created on retry");

  const port2 = bridge.port;
  port2.discFn();
  assert.equal(disconnects, 1);
  assert.equal(bridge.port, null);

  await bridge.ping();
  const port3 = bridge.port;
  assert.notEqual(port3, port2);
  port2.discFn(); // stale disconnect must not clear the newer connection
  assert.equal(bridge.port, port3);
  assert.equal(disconnects, 1);

  // Explicit disconnect settles pending requests and notifies listeners immediately.
  bridge.disconnect();
  assert.equal(bridge.port, null);
  assert.equal(disconnects, 2);
  console.log("bridge handshake recovery/disconnect guard: ok");
}

// ------------------------------------------------------------ background ---

async function makeBackgroundEnv(probeState) {
  const sent = [];
  let messageListener = null;
  const queuedView = { id: 42, host: "example.com", filename: "big.iso", state: "queued", total_bytes: null, downloaded_bytes: 0, speed_bps: 0, error_code: null };
  const probedView = { ...queuedView, state: probeState };
  const fakePort = {
    onMessage: { addListener: (fn) => { messageListener = fn; } },
    onDisconnect: { addListener: () => {} },
    postMessage: (msg) => {
      sent.push(msg);
      const respond = (payload) => setTimeout(() => messageListener({ kind: "response", v: 8, id: msg.id, payload }), 0);
      switch (msg.command.op) {
        case "handshake": respond({ status: "handshake", protocol_version: 8, daemon_version: "0.3.0" }); break;
        case "ping": respond({ status: "pong" }); break;
        case "subscribe_events": respond({ status: "ok" }); break;
        case "add_download": respond({ status: "download", ...queuedView }); break;
        case "enqueue_media": respond({ status: "ok" }); break;
        case "get_download": respond({ status: "download", ...probedView }); break;
        case "list_downloads": respond({ status: "download_list", downloads: [probedView], next_cursor: null }); break;
        case "pause_download":
        case "resume_download":
        case "cancel_download":
          respond({ status: "ok" });
          break;
        default: respond({ status: "error", code: "internal", message: "unexpected op" });
      }
    },
  };
  let onCreatedFn = null;
  let onHeadersFn = null;
  let onRemovedFn = null;
  let onUpdatedFn = null;
  let runtimeMsgFn = null;
  const calls = { cancel: [], erase: [], badge: [], runtimeSent: [] };
  const storageData = {};
  const sessionData = {};
  let resolveStorageGate = null;
  const fakeApi = {
    runtime: {
      connectNative: () => fakePort,
      getURL: (path = "") => `chrome-extension://ofaldcikemkgclnjoeahegfohnaeoakp/${path}`,
      onMessage: { addListener: (fn) => { runtimeMsgFn = fn; } },
      sendMessage: (msg) => {
        calls.runtimeSent.push(msg);
        return Promise.reject(new Error("no popup"));
      },
    },
    storage: {
      local: {
        get: async (keys) => {
          if (resolveStorageGate) {
            await new Promise((r) => {
              resolveStorageGate.push(r);
            });
          }
          return Object.fromEntries(keys.filter((k) => k in storageData).map((k) => [k, storageData[k]]));
        },
        set: async (obj) => { Object.assign(storageData, obj); },
      },
      session: {
        get: async (keys) => Object.fromEntries(keys.filter((k) => k in sessionData).map((k) => [k, sessionData[k]])),
        set: async (obj) => { Object.assign(sessionData, obj); },
      },
      onChanged: { addListener: () => {} },
    },
    downloads: {
      onCreated: { addListener: (fn) => { onCreatedFn = fn; } },
      cancel: async (id) => { calls.cancel.push(id); },
      erase: async (q) => { calls.erase.push(q.id); },
      search: async () => [],
    },
    webRequest: {
      onHeadersReceived: { addListener: (fn) => { onHeadersFn = fn; } },
    },
    tabs: {
      onRemoved: { addListener: (fn) => { onRemovedFn = fn; } },
      onUpdated: { addListener: (fn) => { onUpdatedFn = fn; } },
      onActivated: { addListener: () => {} },
    },
    cookies: { getAll: async () => [{ name: "sid", value: "xyz" }] },
    action: {
      setBadgeText: async (arg) => { calls.badge.push(arg); },
      setBadgeBackgroundColor: async () => {},
    },
  };
  const sandbox = freshSandbox();
  vm.runInContext(shared("bridge.js"), sandbox);
  vm.runInContext(shared("background.js"), sandbox);
  sandbox.AffluxBackground.init(fakeApi);
  return {
    sandbox,
    sent,
    calls,
    triggerCreated: (item) => onCreatedFn(item),
    triggerHeaders: (details) => onHeadersFn(details),
    triggerTabRemoved: (tabId) => onRemovedFn(tabId),
    triggerTabUpdated: (tabId, info) => onUpdatedFn(tabId, info),
    sendMsg: (msg, sender = {}) => new Promise((resolve) => runtimeMsgFn(msg, sender, resolve)),
    getState: () => new Promise((resolve) => runtimeMsgFn({ type: "afflux:getState" }, {}, resolve)),
  };
}

async function testBackgroundProbeGating() {
  // Probe succeeds (downloading) -> browser copy cancelled after handoff.
  {
    const env = await makeBackgroundEnv("downloading");
    env.triggerCreated({ id: 7, url: "https://example.com/big.iso", finalUrl: "https://example.com/big.iso", filename: "/home/u/Downloads/big.iso" });
    await new Promise((r) => setTimeout(r, 150));
    const add = env.sent.find((m) => m.command.op === "add_download");
    assert.ok(add, "add_download sent");
    assert.equal(add.command.url, "https://example.com/big.iso");
    assert.equal(add.command.filename, "big.iso");
    assert.equal(add.command.cookies, "sid=xyz");
    assert.equal(add.command.user_agent, "TestUA/1.0");
    assert.ok(env.sent.some((m) => m.command.op === "get_download"), "probe was verified before cancel");
    assert.equal(JSON.stringify(env.calls.cancel), JSON.stringify([7]), "browser copy cancelled after successful probe");
    assert.equal(JSON.stringify(env.calls.erase), JSON.stringify([7]));

    const state = await env.getState();
    assert.equal(state.connected, true);
    assert.equal(state.downloads.length, 1);
    assert.equal(state.downloads[0].id, 42);
  }
  // Probe fails (failed state) -> browser copy left untouched.
  {
    const env = await makeBackgroundEnv("failed");
    env.triggerCreated({ id: 9, url: "https://example.com/big.iso", finalUrl: "https://example.com/big.iso", filename: "/home/u/Downloads/big.iso" });
    await new Promise((r) => setTimeout(r, 150));
    assert.ok(env.sent.some((m) => m.command.op === "add_download"), "add was attempted");
    assert.equal(JSON.stringify(env.calls.cancel), JSON.stringify([]), "browser copy NOT cancelled when probe fails");
    assert.equal(JSON.stringify(env.calls.erase), JSON.stringify([]));
  }
  console.log("background probe-gated interception: ok");
}

async function testMediaSnifferAndPowerFeatures() {
  const env = await makeBackgroundEnv("downloading");
  const classify = env.sandbox.AffluxClassifyMedia;

  // HLS / DASH manifests accepted regardless of size
  const hls = classify({
    tabId: 7,
    url: "https://cdn.example.com/live/master.m3u8?token=secret",
    statusCode: 200,
    responseHeaders: [{ name: "Content-Type", value: "application/vnd.apple.mpegurl" }],
  });
  assert.equal(hls.kind, "hls");
  assert.equal(hls.isManifest, true);
  assert.equal(hls.filename, "master.m3u8");

  const dash = classify({
    tabId: 7,
    url: "https://cdn.example.com/vod/manifest.mpd",
    statusCode: 200,
    responseHeaders: [{ name: "Content-Type", value: "application/dash+xml; charset=utf-8" }],
  });
  assert.equal(dash.kind, "dash");
  assert.equal(dash.isManifest, true);

  // Direct MP4 with 206 byte 0 accepted, mid-stream 206 rejected
  const mp4Start = classify({
    tabId: 7,
    url: "https://cdn.example.com/video.mp4",
    statusCode: 206,
    responseHeaders: [
      { name: "Content-Type", value: "video/mp4" },
      { name: "Content-Range", value: "bytes 0-65535/2097152" },
    ],
  });
  assert.equal(mp4Start.kind, "video");
  assert.equal(mp4Start.sizeBytes, 2097152);
  assert.equal(mp4Start.isManifest, false);

  assert.equal(
    classify({
      tabId: 7,
      url: "https://cdn.example.com/video.mp4",
      statusCode: 206,
      responseHeaders: [
        { name: "Content-Type", value: "video/mp4" },
        { name: "Content-Range", value: "bytes 65536-131071/2097152" },
      ],
    }),
    null,
  );

  // Segment chunks, tiny direct files, and embedded credentials rejected
  assert.equal(
    classify({
      tabId: 7,
      url: "https://cdn.example.com/seg001.ts",
      statusCode: 200,
      responseHeaders: [{ name: "Content-Type", value: "video/mp2t" }],
    }),
    null,
  );
  assert.equal(
    classify({
      tabId: 7,
      url: "https://cdn.example.com/tiny.mp3",
      statusCode: 200,
      responseHeaders: [
        { name: "Content-Type", value: "audio/mpeg" },
        { name: "Content-Length", value: "4096" },
      ],
    }),
    null,
  );
  assert.equal(
    classify({
      tabId: 7,
      url: "https://user:pass@cdn.example.com/video.mp4",
      statusCode: 200,
      responseHeaders: [{ name: "Content-Type", value: "video/mp4" }],
    }),
    null,
  );

  // End-to-end sniffer storage, dedupe, badge, and navigation cleanup
  env.triggerHeaders({
    tabId: 7,
    url: "https://cdn.example.com/live/master.m3u8",
    statusCode: 200,
    responseHeaders: [{ name: "Content-Type", value: "application/x-mpegurl" }],
  });
  env.triggerHeaders({
    tabId: 7,
    url: "https://cdn.example.com/live/master.m3u8",
    statusCode: 200,
    responseHeaders: [{ name: "Content-Type", value: "application/x-mpegurl" }],
  });
  // Direct media with rotating query tokens dedupes by origin+pathname
  env.triggerHeaders({
    tabId: 7,
    url: "https://cdn.example.com/clip.mp4?sig=1",
    statusCode: 200,
    responseHeaders: [{ name: "Content-Type", value: "video/mp4" }, { name: "Content-Length", value: "100000" }],
  });
  env.triggerHeaders({
    tabId: 7,
    url: "https://cdn.example.com/clip.mp4?sig=2",
    statusCode: 200,
    responseHeaders: [{ name: "Content-Type", value: "video/mp4" }, { name: "Content-Length", value: "100000" }],
  });
  // Chunk query param & googlevideo.com rejected
  assert.equal(
    classify({
      tabId: 7,
      url: "https://cdn.example.com/videoplayback?range=0-1000",
      statusCode: 200,
      responseHeaders: [{ name: "Content-Type", value: "video/mp4" }],
    }),
    null,
  );
  assert.equal(
    classify({
      tabId: 7,
      url: "https://rr1---sn-abc.googlevideo.com/videoplayback?itag=22",
      statusCode: 200,
      responseHeaders: [{ name: "Content-Type", value: "video/mp4" }],
    }),
    null,
  );
  await new Promise((r) => setTimeout(r, 20));
  const tabMedia = await env.sendMsg({ type: "afflux:getTabMedia", tabId: 7 });
  assert.equal(tabMedia.items.length, 2);
  assert.ok(env.calls.badge.some((b) => b.tabId === 7 && b.text === "2"));
  assert.ok(env.calls.runtimeSent.some((m) => m.type === "afflux:media_changed" && m.tabId === 7));

  env.triggerTabUpdated(7, { url: "https://other.example.com/" });
  assert.equal((await env.sendMsg({ type: "afflux:getTabMedia", tabId: 7 })).items.length, 0);

  // Page-host bypass suppresses CDN media initiated from bypassed site
  await env.sendMsg({ type: "afflux:addBypass", host: "skip.example.com" });
  env.triggerHeaders({
    tabId: 9,
    initiator: "https://skip.example.com",
    url: "https://cdn.other.com/video.mp4",
    statusCode: 200,
    responseHeaders: [{ name: "Content-Type", value: "video/mp4" }, { name: "Content-Length", value: "100000" }],
  });
  await new Promise((r) => setTimeout(r, 20));
  assert.equal((await env.sendMsg({ type: "afflux:getTabMedia", tabId: 9 })).items.length, 0);

  // Manifest-only sends route directly through enqueueMedia (with fragment URLs intact)
  const manifestSend = await env.sendMsg({
    type: "afflux:sendMediaItem",
    url: "https://cdn.example.com/live/master.m3u8?token=abc#frag",
    isManifest: true,
  });
  assert.equal(manifestSend.ok, true);
  assert.equal(manifestSend.mode, "media");

  const overlayManifest = await env.sendMsg({
    type: "afflux:enqueueOverlayVideo",
    src: "https://cdn.example.com/vod/index.mpd?exp=1#t=5",
    pageUrl: "https://site.example.com/watch",
  });
  assert.equal(overlayManifest.ok, true);
  assert.equal(overlayManifest.mode, "media");

  // Overlay video routing: blob / YouTube -> enqueue_media; direct MP4 -> add_download
  const blobRes = await env.sendMsg({
    type: "afflux:enqueueOverlayVideo",
    src: "blob:https://www.youtube.com/1234",
    pageUrl: "https://www.youtube.com/watch?v=abc",
  });
  assert.equal(blobRes.ok, true);
  assert.equal(blobRes.mode, "media");

  const directRes = await env.sendMsg({
    type: "afflux:enqueueOverlayVideo",
    src: "https://cdn.example.com/movie.mp4",
    pageUrl: "https://site.example.com/watch",
  });
  assert.equal(directRes.ok, true);
  assert.equal(directRes.mode, "download");

  // Batch handoff validates URLs, skips manifests, and reports oversized counts
  const batchRes = await env.sendMsg({
    type: "afflux:sendBatchLinks",
    referer: "https://site.example.com/files",
    links: [
      { url: "https://site.example.com/a.zip", filename: "a.zip" },
      { url: "javascript:alert(1)", filename: "bad" },
      { url: "https://user:pass@site.example.com/b.zip", filename: "cred.zip" },
      { url: "https://site.example.com/stream.m3u8?t=1#x", filename: "stream.m3u8" },
      { url: "https://site.example.com/c.pdf", filename: "c.pdf" },
    ],
  });
  assert.equal(batchRes.ok, true);
  assert.equal(batchRes.queued, 2);
  assert.equal(batchRes.failed, 2);
  assert.equal(batchRes.skippedManifests, 1);
  assert.equal(batchRes.skippedLimit, 0);

  // Content-script RPC isolation
  const contentSender = { tab: { id: 1 }, url: "https://evil.example.com/" };
  const blocked = await env.sendMsg({ type: "afflux:getState" }, contentSender);
  assert.equal(blocked.ok, false);
  assert.equal(blocked.code, "forbidden");
  const blockedBatch = await env.sendMsg({ type: "afflux:sendBatchLinks", links: [] }, contentSender);
  assert.equal(blockedBatch.ok, false);
  assert.equal(blockedBatch.code, "forbidden");
  for (const op of ["afflux:pauseDownload", "afflux:resumeDownload", "afflux:cancelDownload", "afflux:saveOptions", "afflux:getOptions", "afflux:reconnect"]) {
    const r = await env.sendMsg({ type: op, id: 42 }, contentSender);
    assert.equal(r.ok, false, `${op} must be blocked from content scripts`);
    assert.equal(r.code, "forbidden");
  }
  const allowedCfg = await env.sendMsg({ type: "afflux:getContentConfig", host: "skip.example.com" }, contentSender);
  assert.equal(allowedCfg.enabled, false);
  assert.equal((await env.sendMsg({ type: "afflux:getContentConfig", host: "sub.skip.example.com" }, contentSender)).enabled, false);
  assert.equal((await env.sendMsg({ type: "afflux:getContentConfig", host: "allow.example.com" }, contentSender)).enabled, true);

  // Host-only bypass rule does not match subdomains
  await env.sendMsg({ type: "afflux:addBypass", host: "exact.example.net", includeSubdomains: false });
  assert.equal((await env.sendMsg({ type: "afflux:getContentConfig", host: "exact.example.net" }, contentSender)).enabled, false);
  assert.equal((await env.sendMsg({ type: "afflux:getContentConfig", host: "sub.exact.example.net" }, contentSender)).enabled, true);

  // ID-only popup controls work from extension pages
  assert.equal((await env.sendMsg({ type: "afflux:pauseDownload", id: 42 })).ok, true);
  assert.equal((await env.sendMsg({ type: "afflux:resumeDownload", id: 42 })).ok, true);
  assert.equal((await env.sendMsg({ type: "afflux:cancelDownload", id: 42 })).ok, true);
  assert.equal((await env.sendMsg({ type: "afflux:reconnect" })).connected, true);

  // Options persistence and Alt+Click validation
  const saved = await env.sendMsg({
    type: "afflux:saveOptions",
    overlayEnabled: true,
    altClickEnabled: true,
    interceptRules: { mimeEnabled: true, mimeTypes: ["application/zip"], extEnabled: true, extensions: [".iso", "7z"] },
  });
  assert.equal(saved.ok, true);
  assert.equal(JSON.stringify(saved.interceptRules.extensions), JSON.stringify(["iso", "7z"]));
  assert.equal((await env.sendMsg({ type: "afflux:altClickLink", url: "https://site.example.com/file.zip" }, contentSender)).ok, true);
  assert.equal((await env.sendMsg({ type: "afflux:altClickLink", url: "javascript:alert(1)" }, contentSender)).ok, false);
  await env.sendMsg({ type: "afflux:saveOptions", altClickEnabled: false });
  assert.equal((await env.sendMsg({ type: "afflux:altClickLink", url: "https://site.example.com/file.zip" }, contentSender)).ok, false);
  await env.sendMsg({ type: "afflux:saveOptions", altClickEnabled: true });

  // Embedded iframe inherits bypass from top-level tab URL (both overlay config & alt-click).
  const bypassedIframeSender = { tab: { id: 2, url: "https://skip.example.com/watch" }, url: "https://player.other.net/embed" };
  const iframeCfg = await env.sendMsg({ type: "afflux:getContentConfig", host: "player.other.net" }, bypassedIframeSender);
  assert.equal(iframeCfg.enabled, false);
  assert.equal(iframeCfg.altClickEnabled, false);
  assert.equal((await env.sendMsg({ type: "afflux:altClickLink", url: "https://cdn.other.net/file.zip" }, bypassedIframeSender)).ok, false);

  // Intercept rules filter non-matching extensions when configured and allow all when empty/disabled.
  await env.sendMsg({
    type: "afflux:saveOptions",
    interceptRules: { mimeEnabled: true, mimeTypes: ["application/zip"], extEnabled: true, extensions: ["iso"] },
  });
  const callsBefore = env.sent.filter((m) => m.command.op === "add_download").length;
  env.triggerCreated({ id: 99, url: "https://example.com/notes.txt", finalUrl: "https://example.com/notes.txt", filename: "notes.txt", mime: "text/plain" });
  await new Promise((r) => setTimeout(r, 40));
  assert.equal(env.sent.filter((m) => m.command.op === "add_download").length, callsBefore, "non-matching ext/mime not intercepted");

  // Empty lists allow all HTTP/HTTPS downloads again.
  await env.sendMsg({
    type: "afflux:saveOptions",
    interceptRules: { mimeEnabled: false, mimeTypes: [], extEnabled: false, extensions: [] },
  });
  env.triggerCreated({ id: 100, url: "https://example.com/notes.txt", finalUrl: "https://example.com/notes.txt", filename: "notes.txt", mime: "text/plain" });
  await new Promise((r) => setTimeout(r, 60));
  assert.equal(env.sent.filter((m) => m.command.op === "add_download").length, callsBefore + 1, "disabled rules allow interception");

  console.log("media sniffer / overlay / batch handoff / isolation: ok");
}

await testBridgeWire();
await testBridgeHandshakeRecovery();
await testBackgroundProbeGating();
await testMediaSnifferAndPowerFeatures();
console.log("ALL EXTENSION TESTS PASSED");
