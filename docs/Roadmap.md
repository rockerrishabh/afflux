# Download Manager Roadmap

A cross-platform download manager in Rust, with browser extensions and video/music grabbing, distributed without any app or extension store.

## Assumptions

- Open source, **GPL-3.0-only** (`cargo-deny` + dependency/binary license audit across Rust, npm, Gradle, Python, FFmpeg, and JS runtimes).
- One experienced developer, full time. Week estimates are rough.
- v1.0 ships on **Windows, Linux, Android, Chrome/Edge (manual Developer mode) and Firefox (Mozilla-signed unlisted `.xpi`)**.
- macOS follows once notarization is funded. iPhone gets a remote-control web page first.
- All platform and storage assumptions marked for Phase 0 remain **conditional** until proven by the Phase 0 exit gates.

## Stack

| Part               | Choice                                                         |
| ------------------ | -------------------------------------------------------------- |
| Engine             | Rust, Tokio, `reqwest` (`http1_only` per profile behind trait) |
| Storage            | SQLite (`rusqlite`, WAL, `synchronous=FULL`)                   |
| Desktop UI         | Tauri 2, Svelte 5, TypeScript                                  |
| Android UI         | Kotlin, Jetpack Compose, UniFFI                                |
| Extension          | TypeScript WebExtension, Manifest V3                           |
| Media              | `yt-dlp`, FFmpeg, Deno (desktop)                               |
| Android media      | `youtubedl-android` (Python, `yt-dlp`, FFmpeg, QuickJS)        |
| Torrents (v1.x)    | `librqbit` (Apache-2.0)                                        |
| FTP / SFTP (v1.x)  | `suppaftp`, `russh-sftp`                                       |
| Secrets, logs, CLI | `keyring`, XChaCha20-Poly1305, Argon2id, `tracing`, `clap`     |

## Workspace (Lean Growth)

Create crates only as implementation begins—no empty placeholder crates or speculative abstractions in Phase 0. Target steady-state layout:

```text
crates/
  domain/       optional pure IDs, states, errors, capabilities (zero Tokio/UI/SQLite deps)
  core/         HTTP engine, SegmentLease fencing, resume validation, limits, path/FD targets
  media/        media backend traits, yt-dlp/FFmpeg adapters (native HLS/DASH deferred to v1.x)
  store/        SQLite schema, migrations, AEAD-encrypted secret storage
  service/      authoritative job actor, queues, scheduler, rules, events
  ipc/          typed wire contracts shared by app, CLI, native-host, and daemon
  native-host/  browser bridge
  android-ffi/  UniFFI bindings for Android
  cli/          afflux CLI and affluxd headless daemon
  protocols/    FTP, SFTP, torrent, Metalink (introduced in v1.x)
apps/
  desktop/      Tauri 2 + Svelte 5 desktop app
  android/      Kotlin + Jetpack Compose Android app
extension/
  src/          shared WebExtension implementation
  chromium/     Chromium unpacked configuration (fixed key)
  firefox/      Firefox configuration (unlisted AMO ID + permanent HTTPS update_url)
testserver/     deliberately unreliable HTTP server
docs/adr/       Architecture Decision Records (ADR-0001..ADR-0012)
.github/workflows/
```

The UI never downloads anything itself. A single process owns SQLite and active transfers via an exclusive OS file lock, with an authoritative service actor mediating all job-state mutations. See [Architecture.md](Architecture.md) for full invariants and protocol contracts.

## Incremental Release Sequence

Rather than withholding every deliverable until a monolithic v1.0, ship qualified incremental milestones while keeping the full Phase 0–6 scope intact:

| Release    | Scope                                                        |
| ---------- | ------------------------------------------------------------ |
| **v0.1**   | Rust HTTP engine, crash-safe storage, and CLI (`afflux`)     |
| **v0.2**   | Windows desktop alpha (Tauri + Svelte 5)                     |
| **v0.3**   | Linux desktop qualification (AppImage, `.deb`, `.rpm`)       |
| **v0.4**   | Chromium (manual unpacked) and Firefox (signed `.xpi`) capture |
| **v0.5**   | Desktop `yt-dlp` / FFmpeg / Deno media integration           |
| **v0.6**   | Android HTTP downloader (Jetpack Compose + UniFFI)           |
| **v0.7**   | Android `youtubedl-android` media integration                |
| **v0.8–0.9** | Reliability, compatibility, and release qualification        |
| **v1.0**   | Qualified Windows, Linux, Android, and supported extensions  |
| **v1.x**   | Native HLS/DASH, torrents, FTP/SFTP, crawler, automation, deferred features |
| **v2.x**   | Optional Apple platforms (macOS notarized `.dmg`, Safari, iOS) |

**Rough baseline effort:** v1.0 ~34–45 weeks; all phases ~48–65 weeks (solo full-time developer, uncalibrated).

---

## Phase 0: Foundations and Risk Gates

Do not begin full Phase 1 implementation until all 11 feasibility and architecture gates pass with recorded evidence:

- [x] **HTTP representation validation:** Verify 200, 206, 416, changed `ETag`/`Last-Modified`, malformed `Content-Range`, and unexpected `Content-Encoding` handling against `testserver/` (`phase0_gates.rs`)
- [x] **Segment ownership and writer fencing:** Prove `SegmentLease` rejects stale/out-of-range writes, preserves non-overlapping `[start, end)` ranges, and bounds queue memory (`phase0_gates.rs` + `proptest`)
- [x] **Durable storage and finalization:** Demonstrate 4-cursor barrier ($C_{\mathrm{db}} \le C_{\mathrm{synced}} \le C_{\mathrm{written}} \le C_{\mathrm{received}}$), `sync_data()` before SQLite `synchronous=FULL` commit, `finalization_intents` recovery, and power-cut simulation (`phase0_gates.rs`)
- [x] **Desktop process ownership and IPC:** Verify exclusive data-dir OS lock, concurrent startup contention, user-scoped authenticated local IPC, and owner exit behavior (`crates/ipc`)
- [x] **Browser handoff feasibility:** Verify real Chrome and Firefox capture, pause/cancel races, lost acknowledgements, service-worker restart recovery, and Windows `CREATE_BREAKAWAY_FROM_JOB` fallback behavior (`extension` unit tests, live Firefox `pong` & Chrome fixed-ID load, `affluxd-probe` auto-launch + Windows Job-Object breakaway & denied fallback tests)
- [x] **Android lifecycle (real phones):** Verify process death recovery, screen-off transfer, UIDT (`JobService` on Android 14+) / foreground service interruption, and network changes *(Done on real phone 2026-12-15, Motorola Edge 30 Pro: earlier UIDT harness survived swipe-away completing 15/15 ticks, and the SQLite-checkpointed 30s harness in `AffluxTransferService` completed 30/30 ticks (`gen=1, drops=0`, DB `gate6_checkpoint='30|30|1|0|complete'`, `integrity_check=ok`) with screen locked (`power_button` off/on) and Airplane Mode ON mid-run; JobScheduler recorded `3x successful_finish` with no canceled/constraints stops and the checkpoint persisted across multiple swipe-away kills/relaunches (PIDs 10489→11390→12180→14331→15115) — screen-off/Airplane did not stop the UIDT job, so no `onStopJob` pause occurred on device (paused-checkpoint resume covered by `AndroidEngine` reopen tests))*
- [x] **Android storage capability (real phones):** Qualify `MediaStore` seekable/sync/reopen behavior vs automatic app-private staging fallback, explicit FD duplication/ownership, and revoked-permission recovery *(Done on real phone 2026-12-15, Motorola Edge 30 Pro: `MediaStore` `seekable=true, sync=true, staging=false` & SAF `1 B` `pwrite`; persisted SAF URI (`Downloads` document/4507, picked 15:39) reopened `seekable=true, sync=true` in new processes after repeated swipe-away kills (PID 15115, 15:56); deleting the file in Files does **not** revoke access on this provider — `DownloadStorageProvider` recreates it on `"rw"` reopen (new MediaStore row) — whereas `releasePersistableUriPermission` + reopen correctly yielded `SecurityException: Permission Denial` → `state=Waiting for storage permission` + app-staging fallback `ready`)*
- [x] **Media backend qualification:** Verify pinned `yt-dlp`/FFmpeg/Deno execution, `--config-locations -` stdin config, cancellation, orphan cleanup, and `youtubedl-android` + QuickJS on real Android hardware (`crates/media` `ProcessTreeChild` Job-Object/pgid grandchild kill + cookie cleanup tests, plus real-phone `youtubedl-android:0.18.1` `yt-dlp` update `2026.12.12` & `30,073,110` B fetch)
- [x] **Secret storage:** Verify key retrieval (`keyring`, Android Keystore, server key file, portable Argon2id passphrase), `XChaCha20-Poly1305` record encryption, structured redaction, and fail-closed decryption error behavior *(Verified: `crates/store` AEAD/Argon2id/redaction + live Windows `keyring` tests, plus real-phone `AndroidKeyStore + DataStore` `key_id=3036788bffe9059d` 256-bit roundtrip; headless `0600` server key-file loader deferred with Phase 8 server mode)*
- [x] **Distribution feasibility:** Validate Firefox unlisted signing + `updates.json`, Chromium manual unpacked path, desktop Ed25519 manifest trust model, and direct self-signed APK distribution via GitHub Releases (no Google Play Store developer account) *(Verified: Mozilla AMO unlisted `.xpi` signed & installed in Firefox under `{c7f8f82a-7b8e-4e43-9b14-31b7d39f4c01}`, `updates.json`, Chrome fixed-ID unpacked load, `crates/updater` Ed25519 + SHA-256 + anti-downgrade tests, and Android RSA-4096 self-signed APKs verified via `apksigner`)*
- [x] **Architecture and CI guardrails:** Lean workspace, `GPL-3.0-only` + `cargo-deny`, formatting/linting, 1,000-line production-file ratchet (with responsibility priority), dependency boundary checks, and GitHub Actions builds (Windows, Linux, macOS build/test, Android, extensions) *(Verified on GitHub Actions `master` across `Guardrails & Licenses`, `ubuntu-26.04`, `windows-latest`, `macos-latest`, `Android Cross-Compile & APK` including `cargo ndk clippy`, and `WebExtension Check`)*

**Done when:** all 11 Phase 0 gates pass with reproducible evidence and ADRs in [docs/adr/](adr/) are updated with qualification results.

## Phase 1: Engine and CLI (v0.1)

**Transfer**

- [ ] HTTP/1.1 (`http1_only()` cached per network profile behind a transport capability trait) and HTTPS with certificate checks *(Progress 2026-12-15: HTTP/1.1 primary; servers explicitly rejecting it (505) automatically fall back to an ALPN-negotiated HTTP/2 client, with `AFFLUX_FORCE_HTTP2` daemon override. Per-profile client caching lands with proxies below)*
- [ ] Automatic decompression disabled and `Accept-Encoding: identity` sent so byte ranges match server bytes
- [ ] RFC 9110 strong representation validation (`ETag`, `Last-Modified`, `If-Range`, strict `206`/`200`/`416` semantics; weak `ETag` never used for `If-Range`)
- [ ] Static segmentation implemented and verified first; dynamic segmentation added only after fixed-range invariants pass, using fenced `SegmentLease` generations
- [ ] Hierarchical connection limits (initial defaults: 3 active downloads, 8 segments/download, max 16, 8/origin, 32 global, fair scheduling without starvation)
- [ ] Single-connection fallback when ranges or trustworthy representation identity are unavailable
- [ ] Unknown file sizes and redirect validation

**Reliability**

- [ ] Pause, resume, and recovery after a crash or power cut *(Progress 2026-12-15: checkpointed engine (`download_segmented`/`resume_segmented`, periodic `sync_data` barrier + SQLite cursor commits, Ctrl-C pause) behind standalone CLI; kill-mid-download → checkpoint → `resume` completion e2e-tested against `testserver`; power-cut via Phase 0 sim target)*
- [ ] Dedicated blocking writer thread with byte-bounded queue (16–32 MiB global budget), writer sync barrier, and 4-cursor invariant ($C_{\mathrm{db}} \le C_{\mathrm{synced}} \le C_{\mathrm{written}} \le C_{\mathrm{received}}$)
- [ ] Single `.part` file (sparse on Windows after free-space check), `sync_data()` before single-transaction SQLite commit (`synchronous=FULL`) *(Progress 2026-12-15: free-space pre-flight on the staging volume before allocating bounded `.part`; sparse `set_len` allocation retained)*
- [ ] Atomic finalization intent + startup reconciliation table (`finalizing` -> verified rename/publish -> `complete`, no-clobber)
- [ ] Retries with backoff, timeouts, stalled-connection detection (read timeouts excluding throttle delays) *(Progress 2026-12-15: 30s stall/connect timeout, per-segment in-place retries (4 attempts, exponential backoff + jitter, resume from local cursor on stall/reset/EOF/429/5xx), plus service-level exponential-backoff retries (default 3 attempts) resuming from checkpoints; deterministic stall-first testserver route e2e-tested. Throttle-aware stall clocks pending with speed limits)*
- [ ] Resume automatically when the network returns or the app restarts
- [ ] Refresh an expired link without losing progress (retaining partial data only when replacement representation identity matches)
- [ ] Accept both filesystem paths and capability-qualified open file descriptors

**Files and integrity**

- [ ] Filename from `Content-Disposition` or URL, safely cleaned against traversal, Windows reserved names, ADS, UNC, symlinks, junctions, and reparse points *(Progress 2026-12-15: probe extracts Content-Disposition/URL filename, `sanitize_filename` + authorized-dir resolution, rename-on-collision in CLI `add`)*
- [ ] Duplicate handling: rename, overwrite, skip or resume (never clobber unrelated files)
- [ ] SHA-256, SHA-1, MD5 and BLAKE3 verification *(Progress 2026-12-15: streaming verification pre-finalize for all four kinds; expected hash persisted per download (schema v2) and re-verified on resume; CLI `--sha256/--sha1/--md5/--blake3` on `add`/`resume`, mismatch test-covered end to end)*

**Network**

- [ ] Global, per-download, and per-connection token-bucket speed limits on body reads *(Progress 2026-12-15: hierarchical token buckets in `crates/core` applied per-connection → per-download → global on body reads (stall clock measures inter-chunk gaps only, so throttle waits never trip it); daemon-wide limits via `AFFLUX_GLOBAL_LIMIT_BPS`/`AFFLUX_CONNECTION_LIMIT_BPS`, per-download via `--limit-rate` on `add`/`resume`; timing-tested at service and CLI level)*
- [ ] HTTP, HTTPS and SOCKS5 proxies, system proxy (full PAC deferred to v1.x)
- [ ] Per-download isolated credential contexts (Basic/Digest login, bearer tokens, cookies, custom headers; origin-scoped across redirects)
- [ ] IPv4/IPv6 selection

**IPC and CLI**

- [ ] Authoritative `service` actor managing state transitions, coalesced events, and dedicated blocking SQLite writer connection *(Progress 2026-12-15: `crates/service` actor shipped — owns the store/lock, bounded 3 concurrent downloads, generation-fenced engine tasks with per-job cancel, auto-resume on startup; coalesced event stream + single dedicated writer connection pending (engine tasks currently use their own WAL connections))*
- [x] Local IPC (`crates/ipc`: Windows named pipe / Unix socket, current-user scoped, protocol version check) and exclusive data-directory file lock *(Verified 2026-12-15: protocol v2 handshake, per-data-dir daemon endpoint, `DataDirLock` held by `affluxd` + mutating CLI commands, service commands Add/List/Pause/Resume/Remove/Shutdown over IPC)*
- [ ] `afflux` CLI (`add`, `list`, `pause`, `resume`, `remove`, JSON output) and `affluxd` headless entry point for Phase 1 standalone runs *(Progress 2026-12-15: daemon-backed `afflux` (auto-spawns `affluxd`, `stop` command, direct fallback) + long-lived `affluxd` IPC daemon with `--once` mode; kill-daemon → checkpoint → resume e2e-tested)*

**Done when:** all invariants (`I-01`..`I-15`) pass layered verification (unit, property-based, fault injection, deterministic stage crash recovery, 100-kill test, and power-cut simulation). *(Progress 2026-12-15: 100-kill suite implemented and passing (env-gated locally, dedicated CI job; deterministic `AFFLUX_FAILPOINT` exits cover sync/commit/finalize windows, plus seeded transfer kills, cross-volume publication, and retry-path kills — final SHA-256 + SQLite integrity asserted every iteration). Remaining for the gate: proxies/credentials/IP-selection, coalesced service events + dedicated writer connection, dynamic segmentation, expired-link refresh beyond manual `--url`, and expanded power-cut simulation coverage.)*

## Phase 2: Desktop app (v0.2–v0.3)

**Main window**

- [ ] Download list with progress, speed and time left (5,000 jobs smooth without UI stalls)
- [ ] Segment map and speed graph
- [ ] Add-URL dialog showing name, size, resume support, and backend capabilities; "download later"
- [ ] Search, filter, sort, tags, history
- [ ] Rename, move, open folder, redownload, locate missing files
- [ ] Delete from list only, or from disk too

**Organising**

- [ ] Multiple queues, priorities, maximum active downloads, reordering
- [ ] Categories and rules by type, site or size, each with its own folder
- [ ] Batch add: URL list or pattern such as `file[001-100].zip`
- [ ] Import and export lists; backup and restore settings (secrets strictly excluded)

**Scheduling and basic finishing**

- [ ] Start and stop times, repeating schedules
- [ ] Speed limits by time of day
- [ ] Optional antivirus scan (post-download scripts/shutdown, archive extraction, ZIP preview, and advanced quotas deferred to v1.x)

**System integration**

- [ ] Tray icon (destroy WebView when closed to tray to meet <=150 MiB working-set target), notifications, sounds, start at login
- [ ] Keep the computer awake while downloading
- [ ] Clipboard monitoring, drag and drop, floating drop target
- [ ] Custom URL scheme for links into the app
- [ ] Saved site logins encrypted at rest (`XChaCha20-Poly1305` with host-supplied 256-bit key in OS keychain)
- [ ] Per-download proxy
- [ ] Portable mode (isolated by default, Argon2id passphrase for key derivation, explicit reversible opt-in OS integrations, stale-path repair)

**Comfort**

- [ ] Light and dark themes
- [ ] Translations
- [ ] Keyboard shortcuts and screen-reader support

**Done when:** Windows (`v0.2`) and Linux (`v0.3`) alphas pass qualification and you have used it as your only download manager for two weeks.

## Phase 3: Browser extensions (v0.4)

- [ ] Capture eligibility matrix: capture public/authenticated/redirected GETs (and conditional expiring URLs); leave `POST`, `blob:`, `data:`, one-time tokens, and unsupported schemes to the browser
- [ ] Explicit handoff state machine: determine eligibility -> pause browser download -> record handoff intent -> persist provisional job -> cancel browser download only after durable acknowledgement -> reconcile ambiguous crashes/timeouts (`~10s`) to preserve the user's download
- [ ] Setting (on by default): *"Start Afflux when a download is captured"*
- [ ] Rules: file types, minimum size, excluded sites (private-browsing capture disabled unless explicitly enabled)
- [ ] Hold a key to let the browser handle one download
- [ ] Right-click: download link, image, video, or all links
- [ ] Pick links from a page with filters
- [ ] Send scoped cookies, referrer, and user agent (explicit redirect-header rules; no arbitrary `POST` replay in v1.0)
- [ ] Popup with active downloads
- [ ] If the app can't be started or reached (including if `CREATE_BREAKAWAY_FROM_JOB` is denied), the browser downloads the file and shows why
- [ ] Chrome, Edge, Brave, Opera, Vivaldi: manual Developer-mode unpacked folder with fixed `key` and version-skew reload prompt
- [ ] Firefox: unlisted, Mozilla-signed `.xpi` with permanent HTTPS self-hosted `updates.json`
- [ ] App registers the native host and updates the unpacked extension folder

**Done when:** authenticated GET captures and handoff failure/race tests pass on Chrome and Firefox without silently losing downloads.

## Phase 4: Media grabbing (v0.5)

- [ ] Detect video and audio on a page; show a download button
- [ ] Direct media files (`crates/core`)
- [ ] Delegate HLS, DASH, SABR, live downloads, and site extraction to `yt-dlp` (with FFmpeg) for v1.0 behind a replaceable `crates/media` backend trait (native HLS/DASH engine deferred to v1.x)
- [ ] Job-specific capability flags so the UI accurately reflects backend pause/resume, progress precision, and `--limit-rate` bandwidth behavior
- [ ] Expired media links re-extract and resume only when representation equivalence is established; fallback acquires exclusive staging ownership
- [ ] Choose resolution, codec, container and bitrate
- [ ] Audio only: M4A, Opus, MP3, FLAC
- [ ] Subtitles, thumbnails, tags, chapters
- [ ] Playlists and channels, with item selection and skip-already-downloaded tracking
- [ ] Format conversion and muxing with FFmpeg (note `yt-dlp` may also use FFmpeg for transport)
- [ ] Use browser cookies, with permission, via `--config-locations -` (typed config serializer on stdin) and owner-only temp cookie files (cleaned on exit and startup)
- [ ] Update `yt-dlp` separately from the app: embedded public key verifies `SHA2-256SUMS.sig` and binary hash; enforce remote downgrade protection alongside narrowly authorized rollback to a locally retained last-known-good binary (never `yt-dlp -U`)
- [ ] Fetch pinned FFmpeg (re-hosted with exact corresponding source, patches, and build scripts) and pinned Deno on first use, verified by SHA-256; run helpers only by full path with isolated cwd/env (`--ffmpeg-location`, `--js-runtimes`, `--ignore-config`)
- [ ] Publish code signing and privacy policies, then apply to SignPath (treat acceptance as opportunistic, not a hard blocker)

**Done when:** a new `yt-dlp` release fixes a broken site without shipping an app update, helper kill/orphan-cleanup tests pass, and capability reporting matches actual behavior.

## Phase 5: Android (v0.6–v0.7)

- [ ] Shared engine and queue via `crates/android-ffi` (UniFFI) and Jetpack Compose UI (`v0.6` HTTP, `v0.7` media)
- [ ] `crates/service` runs inside a `JobService` / foreground service without requiring an active `Activity`
- [ ] Explicit OS execution states: waiting for OS permission, waiting for network, paused by OS, interrupted by process death, waiting for interaction/storage permission, foreground-service budget exhausted
- [ ] User-initiated data transfer jobs (Android 14+) and foreground service for older versions (respecting Android 15 `dataSync` 6-hour/24h limits and `BOOT_COMPLETED` restrictions)
- [ ] Notification with progress, pause and resume
- [ ] "Share to" from other apps and URL pasting (built-in Android browser deferred to v1.x)
- [ ] Media grabbing via Kotlin-supplied `youtubedl-android` backend (exact version/ABIs/minSdk qualified in Phase 0)
- [ ] Capability-qualified storage: `MediaStore` direct random-access FDs if qualified in Phase 0, with automatic app-private staging + export fallback for arbitrary SAF / non-seekable providers, explicit FD ownership/duplication, and revoked-permission recovery
- [ ] Wi-Fi only, metered-network and battery rules
- [ ] Recover cleanly after reboot, OS preemption, or network change (subject to OS execution eligibility)
- [ ] In-app updater for per-ABI APKs (`PackageInstaller` user-approval flow with signed manifest and SHA-256 verification)

**Done when:** large downloads and `youtubedl-android` fetches survive screen-off, process death, network changes, and storage-provider edge cases across at least three phone brands.

## Phase 6: Release v1.0 (v0.8–v1.0)

- [ ] GitHub Releases as sole release host (separate `stable` and `prerelease` channels, no embedded GitHub API tokens)
- [ ] Windows installer (Tauri updater) and portable build (staged portable updater), signed (SignPath or bought certificate; label early unsigned builds clearly)
- [ ] Linux AppImage (Tauri updater), `.deb`, `.rpm`
- [ ] Signed per-ABI APK distributed directly via GitHub Releases (self-signed RSA-4096 key, consistent app ID; no Play Store developer account)
- [ ] Signed Firefox `.xpi` (with permanent `updates.json`), Chromium manual Developer-mode unpacked bundle
- [ ] Signed auto-updates with embedded public keys, versioned manifests bound to channel/arch/min-version/monotonic sequence, SHA-256 checks, and interrupted-install recovery
- [ ] Re-hosted FFmpeg binaries with exact corresponding source, build scripts, and GPL-3.0-only license compliance
- [ ] Install guide with screenshots for Chromium Developer mode and Android APK install
- [ ] Separate signing keys with offline backups and key-rotation identifiers
- [ ] Third-party license notices across all toolchains

**Done when:** a new user installs from the release page using only the guide, all `I-01`..`I-15` invariants pass, and the next update applies cleanly.

## Phase 7: v1.x — Deferred Power Features, More Protocols, and Site Grabber

- [ ] Native HLS/DASH engine in `crates/media` + `crates/core` (if justified by measurements) and live stream recording/scheduling
- [ ] Built-in safe ZIP/7z extraction (with explicit decompression-bomb and path-traversal limits) and range-aware ZIP preview
- [ ] Full PAC proxy script evaluation, advanced data quotas (hour/day/month), and user-approved post-download automation
- [ ] Android built-in browser with media detection
- [ ] `crates/protocols`: FTP, FTPS, SFTP, torrents/magnets (`librqbit`: file selection, sequential mode, seeding limits), Metalink/multi-mirror, HTTP/2 & HTTP/3 evaluation behind transport capability trait
- [ ] Site grabber: crawl depth, type and size filters, `robots.txt`, rate limits, preview media while downloading

**Done when:** all protocols share the same queue/scheduler while accurately reporting protocol-specific capabilities.

## Phase 8: Automation and Remote Control (v1.x)

- [ ] Production headless service mode (`affluxd`) and Docker image
- [ ] Local API with token and per-command authorization + SSRF/private-network protections
- [ ] Webhooks and event scripts
- [ ] Web page to control the app from a phone, with QR pairing (off by default)
- [ ] Send a link from Android to desktop

**Done when:** an iPhone on the local network can add and monitor downloads securely.

## Phase 9: v2.x — macOS and iPhone

- [ ] Developer ID signing and notarization (99 USD/year)
- [ ] `.dmg` for Apple silicon and Intel
- [ ] Safari extension (subject to Apple distribution rules)
- [ ] Optional sideloaded iPhone app: plain file downloader using background `URLSession`

**Done when:** the Mac app opens without a security override.

---

## Security (Every Phase)

- Local API listens on localhost by default, requires token + command authorization, checks `Origin` and `Host`, and distinguishes local user requests from externally submitted browser/remote requests (SSRF & redirect revalidation against private/loopback/metadata IPs)
- Remote access uses TLS or a private VPN
- Native host validates typed, bounded schemas and enforces capability restrictions (fixed manifest `key` is not cryptographic proof of extension authenticity)
- Destination paths enforce authorized directories, securely created temp files, explicit collision policies, and protection against traversal, Windows reserved names, ADS, UNC, symlinks, junctions, and reparse points
- Mark downloaded files with Windows Mark-of-the-Web and macOS quarantine flags, with explicit failure handling
- Never run downloaded files automatically (and keep user-approved automation strictly separate from downloaded content until v1.x)
- Passwords and cookies are encrypted at rest (`XChaCha20-Poly1305` with `format_version | key_id | nonce | ciphertext_and_tag`, AAD bound to record ID, field/type, and format version; Argon2id in portable mode; host-supplied 256-bit key) and never logged (structured redaction across URLs, headers, redirects, errors, and helper stdout/stderr; exclude from exports/backups; fail closed on decryption error)
- Isolate credential contexts per download; restrict cookies/auth headers to authorized origins across redirects; disable private-browsing capture by default
- Pass URLs to `yt-dlp` after `--`; pass headers via typed stdin config (`--config-locations -`) and cookies via owner-only temp files deleted on exit and startup; isolate cwd/env and bound helper stdout/stderr
- Verify every update and helper program; separate remote downgrade protection from bounded local rollback to last-known-good binary
- No telemetry unless the user opts in

## Testing and Targets

- Layered verification: unit tests, property-based tests (segment arithmetic/splitting/monotonicity), `testserver/` integration, deterministic fault injection & stage-by-stage crash recovery, fuzzing (headers, IPC, manifests), browser native-messaging race tests, physical Android device tests, performance benchmarks, and exact release binary verification
- Enforce invariants `I-01`..`I-15` (see [Architecture.md](Architecture.md))
- Daily check against media sites (post-v0.5)
- Performance & memory budgets (measured against defined reference hardware/workload):
  - Headless idle service: $\le 40\text{ MiB}$ RSS
  - Headless active transfer: $\le 100\text{ MiB}$ RSS
  - Desktop minimized to tray: $\le 150\text{ MiB}$ combined working set
  - Desktop window open: $\le 300\text{ MiB}$ combined working set
  - Throughput: $\ge 90\%$ of qualified local-server baseline
  - UI list: 5,000 jobs smooth without UI stalls; idle CPU $< 1\%$
  - Helper processes (`yt-dlp`, Python, Deno, FFmpeg): separate measured budgets

## Risks

| Risk                                    | Response                                                              |
| --------------------------------------- | --------------------------------------------------------------------- |
| Sites change and grabbing breaks        | Update `yt-dlp` independently with signed verification                |
| Windows or antivirus flags the app      | Label unsigned early builds; sign releases when eligible/funded       |
| SignPath declines a young project       | Buy a certificate or ship signed manifests + checksums until accepted |
| Android tightens sideloading            | Sign APKs consistently and publish checksums + install guide          |
| Chromium unpacked install is awkward    | Document as manual Developer mode; Firefox uses signed `.xpi`         |
| Feature creep delays v1.0               | Defer v1.x/v2.x features and enforce Phase 0 gates before Phase 1     |

## Out of scope

- Breaking DRM (Widevine, PlayReady, FairPlay)
- Getting around paywalls or access controls
- App stores, user accounts, cloud hosting

Users remain responsible for following site terms and copyright law.
