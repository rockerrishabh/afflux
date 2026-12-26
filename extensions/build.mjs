// Assemble loadable extension directories from the shared source.
// No bundler: copies shared files + the per-browser manifest/bootstrap into
// dist/<browser>/, which is what you point the browser at.
//
//   node build.mjs            (from the extensions/ directory)
import { copyFileSync, mkdirSync, rmSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const root = dirname(fileURLToPath(import.meta.url));
const shared = [
  "bridge.js",
  "background.js",
  "content.js",
  "popup.html",
  "popup.js",
  "popup.css",
  "options.html",
  "options.js",
  "options.css",
];

const targets = [
  {
    name: "chromium",
    manifest: "chromium/manifest.json",
    extras: ["chromium/sw.js"],
  },
  {
    name: "firefox",
    manifest: "firefox/manifest.json",
    extras: ["firefox/bootstrap.js"],
  },
];

for (const target of targets) {
  const out = join(root, "dist", target.name);
  rmSync(out, { recursive: true, force: true });
  mkdirSync(out, { recursive: true });
  for (const file of shared) {
    copyFileSync(join(root, "shared", file), join(out, file));
  }
  for (const file of target.extras) {
    copyFileSync(join(root, file), join(out, file.split("/").pop()));
  }
  const iconsOut = join(out, "icons");
  mkdirSync(iconsOut, { recursive: true });
  for (const sz of [16, 32, 48, 128]) {
    copyFileSync(
      join(root, "shared", "icons", `icon-${sz}.png`),
      join(iconsOut, `icon-${sz}.png`),
    );
  }
  copyFileSync(join(root, target.manifest), join(out, "manifest.json"));
  console.log(`built dist/${target.name}`);
}
