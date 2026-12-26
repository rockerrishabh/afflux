# ADR 0001: Afflux Architecture

- **Status:** Accepted
- **License:** `GPL-3.0-only` (publish source, build scripts, and third-party notices for bundled binaries with every release)
- **Targets:** Windows, Linux, Android (macOS out of scope for v1)
- **Boundary:** No DRM circumvention

## Process & Workspace Model

```text
affluxd            ──> afflux-core, afflux-ipc   (rt-multi-thread, sole DB owner)
afflux-desktop     ──> afflux-ipc                (Slint software renderer, exits cleanly)
afflux-tray        ──> afflux-ipc                (ksni/tray-icon + optional Slint SW drop target)
afflux-cli         ──> afflux-ipc                (current_thread)
afflux-nmh         ──> afflux-ipc                (current_thread, allowlist + BrowserDownloadView)
afflux-android     ──> afflux-core               (apps/android/rust, in-process via UniFFI)
```

- `crates/ipc` never depends on `crates/core`.
- `crates/core` never depends on Android, UniFFI, or Slint.
- `apps/android/rust` is excluded from `default-members`, but still compiled by `cargo --workspace` on desktop runners; keep Android-only deps behind `cfg(target_os = "android")`. Scoped `#[allow(unsafe_code)]` may be needed where UniFFI/JNI integration requires it.

## Key Decisions

1. **IPC (no TCP port):** 4-byte little-endian length-prefixed JSON, versioned `Envelope` (`PROTOCOL_VERSION = 8`, never `#[serde(flatten)]` response `payload`), version handshake, paginated `ListDownloads`, strict `afflux-nmh` allowlist (`Handshake`, `Ping`, `AddDownload`, `EnqueueMedia` with `{url, cookies, referer, user_agent}` — page cookies are never blindly forwarded to unrelated extracted CDN track URLs — `GetDownload`, `ListDownloads`, `SubscribeEvents`, and ID-only `PauseDownload`, `ResumeDownload`, `CancelDownload`) + field sanitization + `BrowserDownloadView` (host + filename only).
   - Windows named pipe named by **user SID** (`\\.\pipe\afflux-<USER_SID>`), `first_pipe_instance(true)`, `reject_remote_clients(true)`, protected current-user DACL, **client verifies server SID**.
   - Linux Unix socket (`0700` dir, `0600` socket) + `SO_PEERCRED` UID verification.
   - Windows `afflux-nmh` spawns `affluxd` with `CREATE_BREAKAWAY_FROM_JOB` + `DETACHED_PROCESS` and null stdio (returning a clear error if breakaway is refused).
2. **Persistence & Auth:** `rusqlite` (`bundled`, WAL, single thread, `PRAGMA user_version = 6`, exclusive `afflux.lock`). Call `flush` + `sync_data` **before** committing batched checkpoints; `fsync` parent dir after rename on Linux. Store sanitized URLs (no query/userinfo/path tokens) in the ordinary column; encrypt full URL/cookies/headers/archive passwords in `auth_blob`/keyring using an OS-keyring key (session-only in RAM if no Secret Service exists on Linux).
3. **HTTP Correctness & Errors:** `reqwest` with `socks` feature and explicit `.http1_only()` (HTTP/2 deferred until controlled `M05A` benchmarks justify it), `Accept-Encoding: identity`, exact RFC 9110 §13.1.5 `If-Range`, validate every segment response, no-validator restart from 0 **only** after pause/crash (in-session retries and `Refresh Expired Link` verify a byte overlap; successful link refresh updates stored validators and takes precedence over no-validator restart). Adaptive per-host concurrency stays conservative by default; mirror failover starts whole-file (multi-source segmentation only with trusted checksum or strong matching validators). Auto-resume `queued`/`probing`/`downloading` on daemon startup. Surface structured error codes (expired link 401/403/410, disk full, permission denied, TLS error, remote changed, network timeout, DRM unsupported, extractor unavailable).
4. **Desktop UI & Distribution:** Slint software renderer only (`backend-winit` + `renderer-software`, used under `GPL-3.0-only` with explicit Slint credit in README, About dialog, and third-party notices); `afflux-tray` owns tray/clipboard/drop target with Wayland/GNOME fallbacks. Single lean **per-user** custom Slint installer (`apps/installer`: `%LOCALAPPDATA%\Programs\Afflux` on Windows, `~/.local/share/afflux` + `~/.local/bin` on Linux — registers Chrome, Edge, Brave, and Firefox NMH hosts; no lite/full desktop split). Opt-outable GitHub Releases update check (no telemetry); Ed25519 signature verification via `--verify-update` (GUI updater & AppImage evaluation in `M05E`). Optional cloud sync is deferred (`M08`); remote management is disabled by default.
5. **Android (`v0.7+`, after Desktop `v0.3`–`v0.6`):** Kotlin + Jetpack Compose + proc-macro UniFFI (Ch. 6 spike validated on Android 14 / API 34); WebView behind `BrowserEngine` (6 mitigations); Android 14+ UIDT jobs + WorkManager for queues/reboot; **`lite` & `full` APK flavors** (needed because Android blocks executing downloaded native binaries from writable app data); keystore generated in Chapter 0 for Jan 2027 developer verification.
6. **Media & Extensions:** Hybrid behind `Extractor` trait and optional `media` feature (`aes`, `cbc`, `roxmltree` — native HLS `.m3u8` + AES-128-CBC, native DASH `.mpd`, strict NO-DRM enforcement, paired `yt-dlp` + `yt-dlp-ejs` + pinned recent QuickJS + trimmed `ffmpeg`). Desktop uses auto-managed SHA-256-verified upstream sidecars pinned in a versioned `sidecar-manifest.json` (never `--enable-nonfree` `ffmpeg`). Chromium stays unpacked w/ fixed manifest `key`; Firefox uses Mozilla-signed unlisted self-hosted XPI + `updates.json` (`strict_min_version = 142.0`; public Listed evaluated in `M05E`).
7. **Other Protocols & Archives:** Pure-Rust `librqbit` (`torrent` feature) and FTP/FTPS/SFTP (`ftp` feature, strict SFTP host key verification) planned for `M06`. Safe pure-Rust ZIP/TAR/GZ/XZ/7z extraction with optional explicit-path external RAR tooling (never bundled `unrar`).
