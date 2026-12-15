import { cpSync, mkdirSync, rmSync } from "node:fs";
import { resolve } from "node:path";

const root = resolve(import.meta.dirname, "..");
const jsDir = resolve(root, "dist", "js");

for (const browser of ["chromium", "firefox"]) {
  const outDir = resolve(root, "dist", browser);
  rmSync(outDir, { recursive: true, force: true });
  mkdirSync(outDir, { recursive: true });
  cpSync(jsDir, outDir, { recursive: true });
  cpSync(resolve(root, browser, "manifest.json"), resolve(outDir, "manifest.json"));
  console.log(`Built ${browser} extension -> ${outDir}`);
}
