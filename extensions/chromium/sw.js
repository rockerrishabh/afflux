// Chromium MV3 service-worker entry: load the shared bridge + background
// logic, then start it. Files are copied next to this one by build.mjs.
"use strict";

importScripts("bridge.js", "background.js");

const api = globalThis.browser || globalThis.chrome;
void AffluxBackground.init(api);
