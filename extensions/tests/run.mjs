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
      const respond = (payload) => setTimeout(() => messageListener({ kind: "response", v: 4, id: msg.id, payload }), 0);
      const cmd = msg.command || {};
      switch (cmd.op) {
        case "handshake":
          assert.equal(msg.kind, "request");
          assert.equal(msg.v, 4);
          assert.equal(cmd.protocol_version, 4);
          assert.equal(cmd.client, "nmh");
          respond({ status: "handshake", protocol_version: 4, daemon_version: "0.1.0" });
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

  messageListener({ kind: "event", v: 4, event: { type: "completed", id: 1, total_bytes: 10 } });
  assert.equal(
    JSON.stringify(events),
    JSON.stringify([{ type: "completed", id: 1, total_bytes: 10 }]),
  );

  await assert.rejects(
    bridge.enqueueMedia({ url: "https://www.youtube.com/watch?v=dQw4w9WgXcQ", referer: null, userAgent: "TestUA" }),
    /not installed/,
  );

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
        const respond = (payload) => setTimeout(() => port.msgFn({ kind: "response", v: 4, id: msg.id, payload }), 0);
        if (msg.command.op === "handshake") {
          if (behavior === "fail") respond({ status: "error", code: "version_mismatch", message: "Protocol version mismatch" });
          else respond({ status: "handshake", protocol_version: 4, daemon_version: "0.1.0" });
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
      const respond = (payload) => setTimeout(() => messageListener({ kind: "response", v: 4, id: msg.id, payload }), 0);
      switch (msg.command.op) {
        case "handshake": respond({ status: "handshake", protocol_version: 4, daemon_version: "0.1.0" }); break;
        case "ping": respond({ status: "pong" }); break;
        case "subscribe_events": respond({ status: "ok" }); break;
        case "add_download": respond({ status: "download", ...queuedView }); break;
        case "get_download": respond({ status: "download", ...probedView }); break;
        case "list_downloads": respond({ status: "download_list", downloads: [probedView], next_cursor: null }); break;
        default: respond({ status: "error", code: "internal", message: "unexpected op" });
      }
    },
  };
  let onCreatedFn = null;
  let runtimeMsgFn = null;
  const calls = { cancel: [], erase: [] };
  const storageData = {};
  const fakeApi = {
    runtime: {
      connectNative: () => fakePort,
      onMessage: { addListener: (fn) => { runtimeMsgFn = fn; } },
      sendMessage: () => Promise.reject(new Error("no popup")),
    },
    storage: {
      local: {
        get: async (keys) => Object.fromEntries(keys.filter((k) => k in storageData).map((k) => [k, storageData[k]])),
        set: async (obj) => { Object.assign(storageData, obj); },
      },
      onChanged: { addListener: () => {} },
    },
    downloads: {
      onCreated: { addListener: (fn) => { onCreatedFn = fn; } },
      cancel: async (id) => { calls.cancel.push(id); },
      erase: async (q) => { calls.erase.push(q.id); },
      search: async () => [],
    },
    cookies: { getAll: async () => [{ name: "sid", value: "xyz" }] },
    action: { setBadgeText: async () => {} },
  };
  const sandbox = freshSandbox();
  vm.runInContext(shared("bridge.js"), sandbox);
  vm.runInContext(shared("background.js"), sandbox);
  sandbox.AffluxBackground.init(fakeApi);
  return {
    sent,
    calls,
    triggerCreated: (item) => onCreatedFn(item),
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

await testBridgeWire();
await testBridgeHandshakeRecovery();
await testBackgroundProbeGating();
console.log("ALL EXTENSION TESTS PASSED");
