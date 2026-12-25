# Afflux

<p align="left">
  <img src="assets/icons/afflux-128.png" alt="Afflux logo" width="80" height="80" />
</p>

> **Status: `v0.3.0` (Desktop-first release — moving into `v0.4`)** — Desktop app (Signal Mint Fluent Dark/AMOLED/Light UI, 6-tab Settings, Search, Categories & Queues sidebar, Batch Import, a11y/keyboard nav), daemon (`affluxd` with SQLite schema `v5`, priority/per-host/per-queue `SlotScheduler`, time-window scheduler, shell-free post-download actions + 30s cancellable power countdown, OS keyring proxy), CLI parity, tray helper, Native Messaging host, MV3 browser extensions (`v0.3.0` with media sniffer, `<video>` overlay, batch link grabber, 90s extraction timeout), tracked adaptive HLS/DASH muxing (`ffmpeg` sidecar), per-user Slint installer (`apps/installer` + self-extracting `Afflux-Setup-*.exe` + `.deb` with embedded Windows `.exe` icons), local HTTP/1.1 benchmark harness (`bench_http`), and automated release workflow (`v*` tags + Firefox AMO self-hosted signing) are live. Desktop roadmap before Android: **`v0.4`** (async media extraction, subtitles/thumbnails/chapters/playlists, bounded live recording, adaptive pause/resume, LinkGrabber, Packages, Packagizer-lite, pure-Rust Archive Extractor) → **`v0.5`** (Extensions, Installer rollback, AppImage, signed updater) → **`v0.6`** (feature-gated BitTorrent + FTP/FTPS/SFTP) → **`v0.7+`** (Android Compose + browser).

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
    android/                    Android app (Ch. 6 spike validated on API 34; Compose in Ch. 8)
      rust/      afflux-android Proc-macro UniFFI bridge (in-process afflux-core)
  crates/
    core/        afflux-core    Download engine, SQLite WAL, keyring auth, optional media feature
    ipc/         afflux-ipc     4-byte LE JSON protocol v5 & SID/SO_PEERCRED local transport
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

## Credits & Third-Party Software

- Desktop UI built with [Slint](https://slint.dev/) under `GPL-3.0-only`.
- Optional media extraction/muxing uses SHA-256-verified upstream binaries (`yt-dlp` and `yt-dlp-ejs` under Unlicense, QuickJS under MIT, and `ffmpeg` under LGPL/GPL-3.0+ — never `--enable-nonfree`).
- `cargo-deny` audits Rust crate licenses only; Python, `ffmpeg`, QuickJS, `yt-dlp`, `yt-dlp-ejs`, and Android Gradle dependencies are tracked separately in release compliance packs.
