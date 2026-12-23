# Afflux

> **Status: Pre-alpha, Chapters 0–5 implemented** (workspace/CI foundation, IPC protocol, persistence + HTTP engine, daemon/CLI/NMH/tray, Slint desktop UI, browser interception extensions). Android device app, media extraction, and torrent/FTP are planned for later chapters; the layout and features below reflect what exists today plus those planned pieces.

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
    android/                    Planned Kotlin + Compose Gradle project (lite & full flavors)
      rust/      afflux-android Proc-macro UniFFI bridge (in-process afflux-core)
  crates/
    core/        afflux-core    Download engine, SQLite WAL, keyring auth, protocol traits
    ipc/         afflux-ipc     4-byte LE JSON protocol & SID/SO_PEERCRED local transport
  extensions/                   MV3 extensions (unpacked Chromium, self-hosted signed Firefox XPI)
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
