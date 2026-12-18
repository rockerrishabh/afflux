import {
  cpSync,
  mkdirSync,
  readdirSync,
  readFileSync,
  rmSync,
  statSync,
  writeFileSync,
} from "node:fs";
import { join, relative, resolve } from "node:path";
import { crc32, deflateRawSync } from "node:zlib";

const root = resolve(import.meta.dirname, "..");
const jsDir = resolve(root, "dist", "js");
const pkg = JSON.parse(readFileSync(resolve(root, "package.json"), "utf8"));

function collectFiles(dir, baseDir = dir) {
  const entries = readdirSync(dir).toSorted();
  const out = [];
  for (const entry of entries) {
    if (entry.startsWith(".")) continue;
    const full = join(dir, entry);
    const st = statSync(full);
    if (st.isDirectory()) {
      out.push(...collectFiles(full, baseDir));
    } else if (st.isFile()) {
      out.push({
        rel: relative(baseDir, full).replace(/\\/g, "/"),
        data: readFileSync(full),
      });
    }
  }
  return out;
}

function writeZipArchive(sourceDir, outFile) {
  const files = collectFiles(sourceDir);
  const localChunks = [];
  const centralChunks = [];
  let offset = 0;

  for (const { rel, data } of files) {
    const nameBuf = Buffer.from(rel, "utf8");
    const crc = crc32(data) >>> 0;
    const compressed = deflateRawSync(data);
    const useDeflate = compressed.length < data.length;
    const payload = useDeflate ? compressed : data;
    const method = useDeflate ? 8 : 0;

    const local = Buffer.alloc(30 + nameBuf.length);
    local.writeUInt32LE(0x04034b50, 0);
    local.writeUInt16LE(20, 4);
    local.writeUInt16LE(0x0800, 6);
    local.writeUInt16LE(method, 8);
    local.writeUInt32LE(crc, 14);
    local.writeUInt32LE(payload.length, 18);
    local.writeUInt32LE(data.length, 22);
    local.writeUInt16LE(nameBuf.length, 26);
    nameBuf.copy(local, 30);

    const central = Buffer.alloc(46 + nameBuf.length);
    central.writeUInt32LE(0x02014b50, 0);
    central.writeUInt16LE(20, 4);
    central.writeUInt16LE(20, 6);
    central.writeUInt16LE(0x0800, 8);
    central.writeUInt16LE(method, 10);
    central.writeUInt32LE(crc, 16);
    central.writeUInt32LE(payload.length, 20);
    central.writeUInt32LE(data.length, 24);
    central.writeUInt16LE(nameBuf.length, 28);
    central.writeUInt32LE(offset, 42);
    nameBuf.copy(central, 46);

    localChunks.push(local, payload);
    centralChunks.push(central);
    offset += local.length + payload.length;
  }

  const centralDir = Buffer.concat(centralChunks);
  const eocd = Buffer.alloc(22);
  eocd.writeUInt32LE(0x06054b50, 0);
  eocd.writeUInt16LE(files.length, 8);
  eocd.writeUInt16LE(files.length, 10);
  eocd.writeUInt32LE(centralDir.length, 12);
  eocd.writeUInt32LE(offset, 16);

  writeFileSync(outFile, Buffer.concat([...localChunks, centralDir, eocd]));
}

for (const browser of ["chromium", "firefox"]) {
  const outDir = resolve(root, "dist", browser);
  rmSync(outDir, { recursive: true, force: true });
  mkdirSync(outDir, { recursive: true });
  cpSync(jsDir, outDir, { recursive: true });
  cpSync(resolve(root, "icons"), resolve(outDir, "icons"), { recursive: true });
  cpSync(resolve(root, browser, "manifest.json"), resolve(outDir, "manifest.json"));
  const archiveName =
    browser === "firefox"
      ? `afflux-firefox-${pkg.version}-unsigned.xpi`
      : `afflux-chromium-${pkg.version}.zip`;
  const archivePath = resolve(root, "dist", archiveName);
  writeZipArchive(outDir, archivePath);
  console.log(`Built ${browser} extension -> ${outDir} (archive: ${archivePath})`);
}
