// Zero-dependency cross-platform packager for Afflux browser extensions.
// Produces:
//   dist/afflux-chromium-v<X.Y.Z>.zip   (for unpacked Chrome/Edge loading)
//   dist/afflux-firefox-v<X.Y.Z>.xpi    (for AMO signing / self-hosted Firefox)
//   dist/SHA256SUMS.txt
//
// Enforces numeric-only X.Y.Z versions (extension manifests reject suffixes).
// Uses POSIX '/' paths in ZIP headers (required by Firefox XPI validation).
import { execFileSync } from "node:child_process";
import { createHash } from "node:crypto";
import { readdirSync, readFileSync, rmSync, statSync, writeFileSync } from "node:fs";
import { dirname, join, relative } from "node:path";
import { fileURLToPath } from "node:url";

const root = dirname(fileURLToPath(import.meta.url));
const SEMVER_NUMERIC = /^\d+\.\d+\.\d+$/;

// Precomputed CRC32 table (IEEE 802.3 polynomial 0xedb88320).
const CRC_TABLE = new Uint32Array(256);
for (let i = 0; i < 256; i++) {
  let c = i;
  for (let j = 0; j < 8; j++) {
    c = (c & 1) ? (0xedb88320 ^ (c >>> 1)) : (c >>> 1);
  }
  CRC_TABLE[i] = c >>> 0;
}

function crc32(buf) {
  let c = 0xffffffff;
  for (let i = 0; i < buf.length; i++) {
    c = CRC_TABLE[(c ^ buf[i]) & 0xff] ^ (c >>> 8);
  }
  return (c ^ 0xffffffff) >>> 0;
}

function collectFiles(dir, base = dir) {
  const entries = [];
  for (const name of readdirSync(dir).sort()) {
    const full = join(dir, name);
    const st = statSync(full);
    if (st.isDirectory()) {
      entries.push(...collectFiles(full, base));
    } else if (st.isFile()) {
      const rel = relative(base, full).replace(/\\/g, "/");
      entries.push({ full, name: rel });
    }
  }
  return entries;
}

// Deterministic uncompressed (STORE) ZIP writer — zero dependencies, POSIX paths.
function buildZip(files) {
  const localParts = [];
  const centralParts = [];
  let offset = 0;

  for (const file of files) {
    const data = readFileSync(file.full);
    const nameBuf = Buffer.from(file.name, "utf8");
    const crc = crc32(data);

    // Local file header (30 bytes + name)
    const lfh = Buffer.alloc(30);
    lfh.writeUInt32LE(0x04034b50, 0); // signature
    lfh.writeUInt16LE(20, 4);         // version needed
    lfh.writeUInt16LE(0x0800, 6);     // UTF-8 flag
    lfh.writeUInt16LE(0, 8);          // method: STORE
    lfh.writeUInt16LE(0, 10);         // mod time (deterministic 1980-01-01)
    lfh.writeUInt16LE(0x0021, 12);    // mod date (1980-01-01)
    lfh.writeUInt32LE(crc, 14);
    lfh.writeUInt32LE(data.length, 18);
    lfh.writeUInt32LE(data.length, 22);
    lfh.writeUInt16LE(nameBuf.length, 26);
    lfh.writeUInt16LE(0, 28);         // extra length
    localParts.push(lfh, nameBuf, data);

    // Central directory header (46 bytes + name)
    const cdh = Buffer.alloc(46);
    cdh.writeUInt32LE(0x02014b50, 0); // signature
    cdh.writeUInt16LE(20, 4);         // version made by
    cdh.writeUInt16LE(20, 6);         // version needed
    cdh.writeUInt16LE(0x0800, 8);     // UTF-8 flag
    cdh.writeUInt16LE(0, 10);         // method: STORE
    cdh.writeUInt16LE(0, 12);         // mod time
    cdh.writeUInt16LE(0x0021, 14);    // mod date
    cdh.writeUInt32LE(crc, 16);
    cdh.writeUInt32LE(data.length, 20);
    cdh.writeUInt32LE(data.length, 24);
    cdh.writeUInt16LE(nameBuf.length, 28);
    cdh.writeUInt16LE(0, 30);         // extra len
    cdh.writeUInt16LE(0, 32);         // comment len
    cdh.writeUInt16LE(0, 34);         // disk start
    cdh.writeUInt16LE(0, 36);         // internal attrs
    cdh.writeUInt32LE(0, 38);         // external attrs
    cdh.writeUInt32LE(offset, 42);    // local header offset
    centralParts.push(cdh, nameBuf);

    offset += lfh.length + nameBuf.length + data.length;
  }

  const centralBuf = Buffer.concat(centralParts);
  const eocd = Buffer.alloc(22);
  eocd.writeUInt32LE(0x06054b50, 0);
  eocd.writeUInt16LE(0, 4);
  eocd.writeUInt16LE(0, 6);
  eocd.writeUInt16LE(files.length, 8);
  eocd.writeUInt16LE(files.length, 10);
  eocd.writeUInt32LE(centralBuf.length, 12);
  eocd.writeUInt32LE(offset, 16);
  eocd.writeUInt16LE(0, 20);

  return Buffer.concat([...localParts, centralBuf, eocd]);
}

function sha256Hex(buf) {
  return createHash("sha256").update(buf).digest("hex");
}

function readNumericVersion(manifestPath) {
  const manifest = JSON.parse(readFileSync(manifestPath, "utf8"));
  if (typeof manifest.version !== "string" || !SEMVER_NUMERIC.test(manifest.version)) {
    throw new Error(
      `Invalid extension version "${manifest.version}" in ${manifestPath}; must match X.Y.Z`,
    );
  }
  return manifest.version;
}

execFileSync(process.execPath, [join(root, "build.mjs")], { stdio: "inherit" });

const chromiumVer = readNumericVersion(join(root, "dist", "chromium", "manifest.json"));
const firefoxVer = readNumericVersion(join(root, "dist", "firefox", "manifest.json"));
if (chromiumVer !== firefoxVer) {
  throw new Error(
    `Extension version mismatch: chromium=${chromiumVer}, firefox=${firefoxVer}`,
  );
}

const packages = [
  {
    dir: join(root, "dist", "chromium"),
    outName: `afflux-chromium-v${chromiumVer}.zip`,
  },
  {
    dir: join(root, "dist", "firefox"),
    outName: `afflux-firefox-v${firefoxVer}.xpi`,
  },
];

const distDir = join(root, "dist");
for (const entry of readdirSync(distDir)) {
  if (
    /^afflux-chromium-v.*\.zip$/.test(entry) ||
    /^afflux-firefox-v.*\.xpi$/.test(entry) ||
    entry === "SHA256SUMS.txt"
  ) {
    rmSync(join(distDir, entry), { force: true });
  }
}

const sums = [];
for (const pkg of packages) {
  const files = collectFiles(pkg.dir);
  const archive = buildZip(files);
  const outPath = join(root, "dist", pkg.outName);
  writeFileSync(outPath, archive);
  const digest = sha256Hex(archive);
  sums.push(`${digest}  ${pkg.outName}`);
  console.log(`packaged dist/${pkg.outName} (${archive.length} bytes, sha256=${digest.slice(0, 12)}…)`);
}

writeFileSync(join(root, "dist", "SHA256SUMS.txt"), `${sums.join("\n")}\n`);
console.log("wrote dist/SHA256SUMS.txt");
