# Afflux Browser Extensions

No browser store listings are planned:

- **Chrome / Edge:** load **unpacked** via Developer Mode, using a **fixed extension ID** derived from the manifest `key`.
- **Firefox:** **Mozilla-signed, self-hosted XPI** with explicit `gecko.id`.
- **Transport:** persistent `connectNative` Native Messaging port to `afflux-nmh` (no TCP port).
- **Security boundary:** `afflux-nmh` enforces a strict command allowlist, strips target path/overwrite/post-action fields from `AddDownload`, keeps responses under `< 1 MiB`, and sends only a redacted `BrowserDownloadView` (host + filename only; no cookies, headers, or URL query/path tokens).
- **Versioning:** numeric-only `X.Y.Z` (extension manifests reject `-alpha.1` suffixes).
- **Scope note:** YouTube support is **not in v0.1**; basic YouTube page handoff arrives in **v0.2** alongside `yt-dlp` + `yt-dlp-ejs` + QuickJS.
