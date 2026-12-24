# Afflux Browser Extensions

Intercepts browser downloads and hands them to `affluxd` via the `io.afflux.nmh`
Native Messaging host (auto-started by `afflux-nmh` with job breakaway on
Windows). No browser store listings are planned:

- **Chrome / Edge:** load **unpacked** (`dist/chromium`) via Developer Mode, using a
  **fixed extension ID** derived from the manifest `key`.
  Current ID: `ofaldcikemkgclnjoeahegfohnaeoakp`
- **Firefox:** **Mozilla-signed, self-hosted XPI** with
  `gecko.id = io.afflux.extension` (submission to AMO is for signing only).
- **Transport:** persistent `connectNative` port to `afflux-nmh` (no TCP port).
- **Security boundary:** `afflux-nmh` enforces a strict command allowlist
  (handshake/ping/add/enqueue_media/get/list/subscribe only), strips target path/overwrite/
  post-action fields from `AddDownload`, keeps `EnqueueMedia` to `{url, referer, user_agent}`,
  keeps responses under `< 1 MiB`, and sends only a redacted `BrowserDownloadView`
  (host + filename only; no cookies, headers, or URL query/path tokens). The popup is
  therefore read-only.
- **Interception:** enabled by default, per-site bypass list in the popup.
  Chromium hooks `downloads.onDeterminingFilename`; Firefox (no such hook)
  cancels via `downloads.onCreated`. The browser copy is cancelled only
  after Afflux's probe of the server has succeeded (download leaves
  queued/probing); if the handoff or probe fails, the browser download
  proceeds untouched.
- **Versioning:** numeric-only `X.Y.Z` (extension manifests reject `-alpha.1` suffixes).
- **YouTube handoff (v0.2):** the popup shows a **Send YouTube page to Afflux**
  button on YouTube tabs that forwards the page URL via `enqueue_media` (protocol v3);
  YouTube is never downloaded inside browser JS. `affluxd` currently returns
  `extractor_unavailable` until auto-managed SHA-256-verified sidecars (`yt-dlp` +
  `yt-dlp-ejs` + QuickJS + `ffmpeg`) are wired up.

## Layout

```text
extensions/
  shared/     bridge.js (NMH client), background.js (interception + state
              cache), popup.html/.js/.css
  chromium/   manifest.json (MV3, pinned key), sw.js (service-worker bootstrap)
  firefox/    manifest.json (MV3, gecko.id), bootstrap.js
  build.mjs   copies shared + per-browser files into dist/<browser>/ (plain
              JS, no bundler)
  dist/       generated, gitignored -- load THIS in the browser
```

## Build & load

```powershell
cd extensions
node build.mjs
```

- **Chrome/Edge:** `chrome://extensions` → Developer mode → *Load unpacked* →
  select `extensions/dist/chromium`. Keep the same folder (and the same
  manifest `key`) across reloads or the extension ID changes.
- **Firefox:** `about:debugging#/runtime/this-firefox` → *Load Temporary
  Add-on* → `extensions/dist/firefox/manifest.json` for development;
  distribute the signed XPI for permanent installs.

## Register the Native Messaging host

After building `afflux-nmh` / `afflux-cli` (release binaries), register the
host in each browser profile (HKCU on Windows):

```powershell
afflux-cli register-nmh --chrome-id ofaldcikemkgclnjoeahegfohnaeoakp --firefox-id io.afflux.extension
```

Use `--dry-run` first to print the manifests without writing them.

## The pinned Chromium key

`chromium/manifest.json`'s `key` pins the unpacked extension ID so the NMH
`allowed_origins` registration stays valid. The matching private key lives
**outside this repo** at `%USERPROFILE%\afflux-keys\chrome-extension\afflux-extension.pem`
(back it up with the Android keystore). Losing it means a new ID: regenerate
the keypair, update the manifest, reload unpacked, and re-run
`register-nmh` with the new `--chrome-id`. Never commit the private key.

## Notes / known limits (v0.1)

- MV3 service workers can be terminated while idle, dropping the NMH port;
  the bridge reconnects on the next interception or popup open, and the
  popup always re-fetches the authoritative paginated list on open.
- Downloads that need browser-held credentials still work: cookies for the
  URL, the browser User-Agent, and the referrer (when available) are forwarded
  to `affluxd` and stored only in the encrypted auth blob.
- Popup controls are intentionally limited to what the NMH allowlist permits
  (no pause/resume/cancel from the browser yet).
