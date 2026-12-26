# Afflux Browser Extensions

Intercepts browser downloads and hands them to `affluxd` via the `io.afflux.nmh`
Native Messaging host (auto-started by `afflux-nmh` with job breakaway on
Windows). No browser store listings are planned:

- **Chrome / Edge / Brave:** load **unpacked** (`dist/chromium`) via Developer Mode, using a
  **fixed extension ID** derived from the manifest `key`.
  Current ID: `ofaldcikemkgclnjoeahegfohnaeoakp`
- **Firefox:** **Mozilla-signed, self-hosted unlisted XPI** with
  `gecko.id = {e4e3d1b1-a732-4909-b3e4-888d7a20f7de}` and `strict_min_version = "142.0"`,
  auto-updated via `updates.json`. Public AMO Listed distribution will be evaluated in `M05E`.
  Pre-release installs used `io.afflux.extension` and must be reinstalled once — the GUID is a new extension identity.
- **Transport:** persistent `connectNative` port to `afflux-nmh` (no TCP port, IPC protocol `v8`).
- **Security boundary:** `afflux-nmh` enforces a strict command allowlist
  (`Handshake`, `Ping`, `AddDownload`, `EnqueueMedia`, `GetDownload`, `ListDownloads`,
  `SubscribeEvents`, and ID-only `PauseDownload`/`ResumeDownload`/`CancelDownload`), strips target
  path/overwrite/post-action fields from `AddDownload` (daemon also blocks `OpenFile` and
  `Overwrite` defaults for `ClientKind::Nmh`), keeps `EnqueueMedia` to
  `{url, cookies, referer, user_agent}` (daemon never blindly forwards page cookies to unrelated
  extracted CDN tracks), keeps responses under `< 1 MiB`, and sends only a redacted
  `BrowserDownloadView` (host + filename only; no cookies, headers, or URL query/path tokens).
- **Interception:** enabled by default, with per-site subdomain-aware bypass rules and enforced
  MIME/extension rules configured in the popup or Options dashboard.
  Chromium hooks `downloads.onDeterminingFilename`; Firefox (no such hook)
  cancels via `downloads.onCreated`. The browser copy is cancelled only
  after Afflux's probe of the server has succeeded (download leaves
  queued/probing); if the handoff or probe fails, the browser download
  proceeds untouched.
- **Versioning:** numeric-only `X.Y.Z` (extension manifests reject `-alpha.1` / `-rc.1` suffixes).
- **Media handoff (`v0.4.0`):** the popup shows a **Send page to Afflux**
  button on supported media tabs and forwards HLS (`.m3u8`) / DASH (`.mpd`) streams via `EnqueueMedia`
  (protocol `v8`); video streams are never downloaded inside browser JS. Install optional SHA-256-verified
  sidecars (`yt-dlp` + `yt-dlp-ejs` + QuickJS + `ffmpeg`) from Desktop Settings to enable extraction
  and adaptive muxing.

## Layout

```text
extensions/
  shared/     bridge.js (NMH client), background.js (interception, media sniffer,
              state cache), content.js (floating <video> overlay + multi-frame link collector),
              icons/ (Signal Mint PNGs), popup.html/.js/.css, options.html/.js/.css
  chromium/   manifest.json (MV3, pinned key), sw.js (service-worker bootstrap)
  firefox/    manifest.json (MV3, gecko.id, strict_min_version 142.0), bootstrap.js
  build.mjs   copies shared + per-browser files into dist/<browser>/ (plain
              JS, no bundler)
  package.mjs creates dist/afflux-chromium-vX.Y.Z.zip,
              dist/afflux-firefox-vX.Y.Z.xpi, and dist/SHA256SUMS.txt
  dist/       generated, gitignored -- load THIS in the browser
```

## Build, package & load

```powershell
cd extensions
node build.mjs
node package.mjs   # emits dist/afflux-chromium-vX.Y.Z.zip + dist/afflux-firefox-vX.Y.Z.xpi + SHA256SUMS.txt
```

## Features (`v0.4.0`)

- **Signal Mint Popup & Options Dashboard:** live connection banner, **Intercept downloads** toggle,
  subdomain-aware site bypass, **Send page to Afflux** media handoff, **Detected Media** list,
  paginated **Page Links** grabber, **Recent Downloads** with two-step **Cancel** confirm and
  ID-only **Pause / Resume / Cancel**, plus a scrollable `options.html` dashboard covering
  connection diagnostics, 4-browser summary, setup checklist, bypass rules, MIME/extension
  interception rules, and privacy boundary.
- **Media sniffer:** non-blocking `webRequest.onHeadersReceived` observer detects
  HLS (`.m3u8`), DASH (`.mpd`), direct video (`.mp4`/`.webm`/etc., including `206`
  byte-0 requests), and audio streams per tab, filters out segment chunks
  (`.ts`/`.m4s`/tiny direct files), updates the toolbar badge count, and lets you
  send detected streams or direct files from the popup.
- **Floating `<video>` overlay:** closed Shadow DOM `"Download with Afflux"` pill
  on hover over HTML5 `<video>` elements (`≥ 200×120`), including iframe embeds with an
  `Afflux · iframe` badge. Respects the global interception toggle and top-level/frame
  per-site bypass rules; dismissible per page.
- **Grab all links & `Alt+Click`:** multi-frame scan (`webNavigation.getAllFrames`) of
  `<a href>`, `<video>`, `<audio>`, and large `<img>` URLs (`http:`/`https:` only, no embedded
  credentials, capped at 500), with category filters, batch handoff, context menus, and
  `Alt+Click` direct capture with failure toast.

- **Chrome / Edge / Brave:** `chrome://extensions` (or `edge://extensions` / `brave://extensions`)
  → Developer mode → *Load unpacked* → select `extensions/dist/chromium`. Keep the same folder
  (and the same manifest `key`) across reloads or the extension ID changes.
- **Firefox:** `about:debugging#/runtime/this-firefox` → *Load Temporary
  Add-on* → `extensions/dist/firefox/manifest.json` for development;
  install the Mozilla-signed unlisted `.xpi` for permanent desktop installs.

## Register the Native Messaging host

After building `afflux-nmh` / `afflux-cli` (release binaries), register the
host in each browser profile (HKCU on Windows):

```powershell
afflux-cli register-nmh --chrome-id ofaldcikemkgclnjoeahegfohnaeoakp --firefox-id {e4e3d1b1-a732-4909-b3e4-888d7a20f7de}
```

Use `--dry-run` first to print the manifests without writing them.

## The pinned Chromium key

`chromium/manifest.json`'s `key` pins the unpacked extension ID so the NMH
`allowed_origins` registration stays valid. The matching private key lives
**outside this repo** at `%USERPROFILE%\afflux-keys\chrome-extension\afflux-extension.pem`
(back it up with the Android keystore). Losing it means a new ID: regenerate
the keypair, update the manifest, reload unpacked, and re-run
`register-nmh` with the new `--chrome-id`. Never commit the private key.

## Notes / known limits (`v0.4.0`)

- MV3 service workers can be terminated while idle, dropping the NMH port;
  the bridge reconnects on the next interception or popup open, and the
  popup always re-fetches the authoritative paginated list on open.
- Downloads that need browser-held credentials still work: cookies for the
  URL, the browser User-Agent, and the referrer (when available) are forwarded
  to `affluxd` and stored only in the encrypted auth blob.
- Popup controls are intentionally limited to what the NMH allowlist permits:
  ID-only `Pause`, `Resume`, and `Cancel` (no bulk actions, settings changes,
  destination overrides, or secret reads).
- Prerelease (`-rc.*`) tags publish **unsigned** Firefox `.xpi` builds strictly
  for testing/development; production installs require a signed release artifact.
