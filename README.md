# Afflux

<p align="left">
  <img src="assets/icons/afflux-128.png" alt="Afflux logo" width="80" height="80" />
</p>

> **Status: `v0.4.0` (release candidate `v0.4.0-rc.2` live — Signal Mint workspaces, LinkGrabber, Packages, Archives & Extensions)** — Desktop app (Signal Mint Dark/AMOLED/Light UI with LinkGrabber, Packages & Archive Extractor, Scheduler 24h local-time timeline, tabbed Settings incl. `Archives & Rules`, `Browse…` folder picker, `Name conflict` & `After download` defaults, OS-synced login autostart toggle, redacted `Export Diagnostics`, Search, Categories & Queues sidebar, Batch Import, a11y/keyboard nav, edge states `01–07a`), daemon (`affluxd` with SQLite schema `v6`, IPC `v8`, async media extraction, adaptive pause/resume, bounded `.mkv` live recording, Packagizer-lite rules, encrypted keyring archive passwords, safe pure-Rust ZIP/TAR/GZ/XZ/7z extractor + optional explicit-path external RAR), CLI parity, tray helper, Native Messaging host (ID-only `Pause`/`Resume`/`Cancel` allowlist), MV3 browser extensions (`v0.4.0` with Signal Mint popup, scrollable Options/Onboarding dashboard, multi-frame link scan, context menus, floating overlay + `Afflux · iframe` badge, `Alt+Click`, subdomain bypass, enforced MIME/ext rules), 12-screen per-user Slint installer & maintenance wizard (per-browser Chrome/Edge/Brave/Firefox NMH selection, optional per-user CLI PATH entry, rollback, real SHA-256 sidecar verification, Ed25519 `--verify-update` CLI, clean uninstall with opt-in data purge), and automated release workflow (`v*` tags + Firefox AMO unlisted signing) are live. Desktop roadmap before Android: **`M05`** (engine excellence, browser/LinkGrabber, Media Grabber, Packages/automation, Ed25519 GUI auto-update, minimize-to-tray, AppImage, Firefox Listed evaluation) → **`M06`** (feature-gated BitTorrent + FTP/FTPS/SFTP + desktop qualification) → **`M07+`** (Android Compose + browser).

Cross-platform, low-overhead download manager inspired by **IDM / 1DM / MDM (Mister Download Manager)** for **Windows, Linux, and Android**, licensed under **`GPL-3.0-only`**.

> Afflux does **not** decrypt or circumvent DRM-protected streams.

## Workspace Layout

```text
afflux/
  apps/
    daemon/      affluxd        Headless background daemon (sole SQLite owner)
    tray/        afflux-tray    Tiny tray, clipboard & drop-target helper
    cli/         afflux-cli     Thin IPC client (current_thread)
    nmh/         afflux-nmh     Browser Native Messaging host (allowlist + BrowserDownloadView)
    desktop/     afflux-desktop Slint software-renderer UI client (IPC only)
    installer/   afflux-installer 12-screen per-user Slint setup & maintenance wizard
    android/                    Android app (spike validated on API 34; independent version 0.1.0 until M07A)
      rust/      afflux-android Proc-macro UniFFI bridge (in-process afflux-core)
  crates/
    core/        afflux-core    Download engine, SQLite WAL v6, keyring auth, optional media feature
    ipc/         afflux-ipc     4-byte LE JSON protocol v8 & SID/SO_PEERCRED local transport
  extensions/                   MV3 extensions (unpacked Chromium, self-hosted signed Firefox XPI)
  fuzz/                         cargo-fuzz targets (IPC, HTTP parsers, redactor, HLS/DASH)
  docs/adr/                     Architecture Decision Records
```

## Dependency Graph

```text
affluxd            ──> afflux-core, afflux-ipc
afflux-desktop     ──> afflux-ipc
afflux-tray        ──> afflux-ipc
afflux-cli         ──> afflux-ipc
afflux-nmh         ──> afflux-ipc
afflux-android     ──> afflux-core (in-process via UniFFI)
```

## Common Commands

```powershell
cargo fmt --all --check
cargo clippy -p afflux-core --no-default-features --all-targets --locked -- -D warnings
cargo clippy --workspace --all-features --all-targets --locked -- -D warnings
cargo test --workspace --all-features --locked
cargo deny --locked check licenses
cargo deny --locked check advisories sources
```

When adding a new Cargo workspace member, always pass `--vcs none` (`cargo new --vcs none`).

See [ADR 0001](docs/adr/0001-architecture.md) for the locked architecture.

## Supported Platforms & Known Limitations (`v0.4.0`)

- **Desktop OS:** Windows 10/11 (`x86_64`) and Linux (`x86_64`, `.deb` & portable `.tar.gz`). macOS is outside v1 scope.
- **Browsers:** Chrome, Edge, Brave (unpacked MV3 bundle), and Firefox desktop `142.0+` (Mozilla-signed unlisted `.xpi` with `updates.json`). Prerelease (`-rc.*`) tags publish unsigned Firefox `.xpi` builds strictly for testing.
- **Android:** Early validated spike (`versionName = "0.1.0"`, `versionCode = 1`) versioned independently from desktop until `M07A`.
- **Current limits:** HTTP/1.1 transport only (HTTP/2 deferred until `M05A` benchmarks), no BitTorrent/FTP/FTPS/SFTP yet (`M06`), no minimize-to-tray close handler yet (`M05E`), Ed25519 update verification is CLI-only (`--verify-update`) until `M05E`, and Windows release binaries are not yet Authenticode-signed.

## Credits & Third-Party Software

- Desktop UI built with [Slint](https://slint.dev/) under `GPL-3.0-only`.
- Optional media extraction/muxing uses SHA-256-verified upstream binaries (`yt-dlp` and `yt-dlp-ejs` under Unlicense, QuickJS under MIT, and `ffmpeg` under LGPL/GPL-3.0+ — never `--enable-nonfree`).
- `cargo-deny` audits Rust crate licenses only; Python, `ffmpeg`, QuickJS, `yt-dlp`, `yt-dlp-ejs`, and Android Gradle dependencies are tracked separately in release compliance packs.
