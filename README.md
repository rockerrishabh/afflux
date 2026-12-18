<p align="center">
  <img src="docs/assets/afflux-icon.svg" alt="Afflux" width="96" height="96" />
</p>

# Afflux

A cross-platform, open-source download manager (**GPL-3.0-only**) built on a
crash-safe Rust engine: SQLite-checkpointed progress (`WAL`, `synchronous=FULL`),
fenced segment writers with dynamic tail-splitting, a `sync_data()` barrier before
every commit, atomic no-clobber finalization, and resume that survives process
death.

## Surfaces

| Surface | Status | Notes |
| --- | --- | --- |
| **Engine, CLI & Daemon** (`afflux`, `affluxd`) | Usable (`v0.1.0`) | Segmented HTTP/1.1+HTTP/2, dynamic splitting, pause/resume, rate limits, proxies, sealed headers, hash verification |
| **Desktop App** (`apps/desktop`) | Early alpha | Tauri 2 + Svelte 5 UI embedding `afflux-service` with system tray support |
| **Browser Extension** (`extension/`) | Experimental | Manifest V3 handoff to `afflux-native-host` / `affluxd` (Firefox signed XPI + Chromium unpacked) |
| **Android App** (`apps/android`) | Early alpha | Jetpack Compose + UniFFI hosting `afflux-service` under a `dataSync` foreground service |

> **Note:** Phase 2+ features (queues, scheduler, `yt-dlp`/FFmpeg media integration,
> torrents, FTP/SFTP) are tracked in [docs/Roadmap.md](docs/Roadmap.md).

## Quick Start (CLI + Daemon)

```sh
cargo build --release -p afflux-cli
# `afflux` (CLI) and `affluxd` (daemon) land in target/release/

afflux add https://example.com/file.zip --name file.zip
afflux list --json
afflux pause 1
afflux resume 1
afflux stop            # stop the daemon (active downloads checkpoint & pause)
affluxd --once         # alternative: resume incomplete jobs in-process, then exit
```

The first mutating command auto-starts `affluxd` in the background (log at
`<data-dir>/affluxd.log`). Only one process (`affluxd` or `afflux-desktop`) may
own a data directory at a time (exclusive `DataDirLock`).

Useful flags and environment variables:
- `--segments N`, `--limit-rate 16K|1M|1048576`, `--header "Name: Value"` (sealed at rest)
- `--sha256/--sha1/--md5/--blake3 HEX` (verified before finalization)
- `--url NEW_URL` on `resume` for expired links
- `AFFLUX_GLOBAL_LIMIT_BPS`, `AFFLUX_CONNECTION_LIMIT_BPS`, `AFFLUX_PROXY_URL`, `AFFLUX_IP_FAMILY=any|ipv4|ipv6`, `AFFLUX_FORCE_HTTP2`
- `AFFLUX_DATA_DIR` (OS app-data dir by default), `AFFLUX_DOWNLOAD_DIR` (`~/Downloads` by default)

## Desktop App (`apps/desktop`)

See [apps/desktop/README.md](apps/desktop/README.md) for local development and
packaging with Tauri 2 + Svelte 5.

## Browser Extension (`extension/`)

1. Build the native messaging host and register it with your browsers:
   ```sh
   cargo build --release -p afflux-native-host -p afflux-cli
   ./target/release/afflux native-host install
   ```
2. **Firefox:** Install the Mozilla-signed unlisted `.xpi` from [Releases](https://github.com/rockerrishabh/afflux/releases) (updates served from <https://rockerrishabh.github.io/afflux/updates.json>).
3. **Chromium:** Run `pnpm install && pnpm build:ext` from the repository root, then load `extension/dist/chromium` unpacked in Developer Mode.

The extension pauses browser downloads before sending them to `afflux-native-host`
and cancels the browser copy only after `affluxd` durably persists the job.

## Android (`apps/android`)

Requires JDK 21, Android SDK/NDK, and `cargo-ndk`:

```sh
cargo xtask build-android --mode debug --lint
```

Release signing uses `AFFLUX_KEYSTORE_*` environment variables or a gitignored
`apps/android/keystore.properties` (generate locally with `cargo xtask init-android-keystore`).
The expected release signing certificate SHA-256 fingerprint is pinned in
[apps/android/signing-cert-sha256.txt](apps/android/signing-cert-sha256.txt) and
verified in CI.

## Development & Checks

Root `package.json` exposes unified `pnpm` task scripts across Rust, Desktop, WebExtension, and Android (`pnpm install` first):

```sh
pnpm check             # fmt:check, lint (clippy + oxlint), JS/TS checks, guardrails, cargo-deny
pnpm fmt               # format Rust (cargo fmt) + JS/TS/Svelte/JSON (oxfmt)
pnpm lint              # clippy + oxlint (--deny-warnings)
pnpm test              # Rust headless tests + WebExtension tests
pnpm check:desktop     # Desktop UI check/build + Tauri clippy
pnpm test:desktop      # Desktop UI build + Tauri Rust unit tests
pnpm build:cli         # Build release afflux, affluxd, afflux-native-host
pnpm build:android     # Android JNI, UniFFI, lint, Kotlin unit tests & Debug APKs
```

Or run Cargo directly:
```sh
cargo fmt --all -- --check
cargo clippy --workspace --exclude afflux-desktop --all-targets -- -D warnings
cargo test --workspace --exclude afflux-desktop
cargo deny check
cargo xtask check-guardrails
```

CI pins Rust **1.100.1** and checks the declared **1.89.0** MSRV.
`AFFLUX_FAILPOINT` hooks (used by the 100-kill suite) live in `crates/core/src/http.rs`.

## Documentation

- [Architecture](docs/Architecture.md) — contracts, invariants `I-01`..`I-15`, state machines
- [Roadmap](docs/Roadmap.md) — phased plan and current status
- [ADRs](docs/adr/) — architecture decision records
- [Contributing](CONTRIBUTING.md) · [Code of Conduct](CODE_OF_CONDUCT.md) · [Security](SECURITY.md) · [Changelog](CHANGELOG.md)

## License

GPL-3.0-only. See [LICENSE](LICENSE).
