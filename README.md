# Afflux

> **Status: Pre-alpha, Chapters 0–7 implemented** (workspace/CI foundation, IPC protocol v3, persistence + HTTP engine, daemon/CLI/NMH/tray, Slint desktop UI, browser interception extensions, Android Ch. 6 device spike, and core HLS/DASH/extractor media engine). Auto-managed desktop media sidecars, Fluent UI redesign, tray clipboard/drop target, extension power features, per-user Slint installer, full Android Compose app + built-in browser, and BitTorrent/FTP are next.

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
    ipc/         afflux-ipc     4-byte LE JSON protocol v3 & SID/SO_PEERCRED local transport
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
