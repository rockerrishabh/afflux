// Firefox background-page entry (loaded after bridge.js and background.js).
"use strict";

const api = globalThis.browser || globalThis.chrome;
void AffluxBackground.init(api);
