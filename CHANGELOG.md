# Changelog

All notable changes are documented here. Format based on
[Keep a Changelog](https://keepachangelog.com/); versions follow the
project roadmap milestones (see [docs/Roadmap.md](docs/Roadmap.md)).

## [Unreleased]

## [0.1.2] - 2026-12-18

### Added
- Desktop app now serves the daemon IPC endpoint from its embedded service,
  bundles `afflux-native-host` as a Tauri sidecar in installers, and
  registers it with browsers on first run; the native host no longer
  requires a sibling `affluxd` when an IPC server is already reachable.
- Desktop service startup retries while another Afflux process owns the
  data dir and surfaces the real startup error in the UI.
- Android engine forwards Rust panics to logcat (`afflux` tag) and
  `panic.log`; queued downloads now surface probe errors in the UI
  instead of vanishing into a detached thread.

### Fixed
- Android engine transparently restarts its embedded service actor after
  it stops, instead of failing every call with `service actor stopped`.
- Android HTTPS transfers no longer panic the service actor: reqwest
  clients on Android now use bundled WebPKI roots instead of the
  uninitialized `rustls-platform-verifier`.
- Cross-device finalize on Android/FUSE now syncs via a writable handle,
  falls back to rename when `link(2)` is unsupported, and marks jobs
  `Failed` instead of stranding them in `Finalizing`.

## [0.1.1] - 2026-12-18

### Changed
- Unified `apps/desktop/src-tauri` into the root Cargo workspace (single
  `Cargo.lock`, shared `fmt`/`cargo-deny`/guardrails coverage, excluded from
  `default-members` so headless builds stay WebKit-free), and unified JS/TS
  packages under a `pnpm` workspace with root `package.json` scripts.
- Replaced `scripts/*.py` and `scripts/*.ps1` helpers with a pure-Rust `xtask`
  crate (`cargo xtask check-guardrails`, `build-android`, `init-android-keystore`,
  `release`) and added `afflux native-host install` for cross-platform browser
  native-messaging registration.
- Split oversized modules (`crates/store/src/repo.rs`, `crates/service/src/lib.rs`,
  `crates/core/src/http.rs`) by responsibility, centralized `JobState` and
  `CollisionPolicy` serialization in `crates/domain`, and unified CLI direct
  fallback and `affluxd --once` onto `afflux-service`.
- Reorganized integration tests by capability/invariant and added Rust unit tests
  for `afflux-desktop` and Kotlin unit tests for `apps/android`.
- Overhauled GitHub Actions (`ci.yml`, `kill-suite.yml`, `release.yml`) with
  concurrency cancellation, surface-aware CI gating (`cargo xtask ci-changes` +
  `CI Status` summary check), sampled `kill-suite` on `master` pushes (full
  100-scenario suite weekly/manual), Linux + Windows desktop CI/release builds,
  `xtask` release helpers, `.github/CODEOWNERS`, and `.github/dependabot.yml`.

### Removed
- Deleted the obsolete Phase-0 `affluxd-probe` binary, dummy `handle_ipc_stream`
  stub, and Android Phase-0 Gate 6/7/8/9 harness UI/service scaffolding.

### Added
- `CODE_OF_CONDUCT.md`, `.github/PULL_REQUEST_TEMPLATE.md`, `.github/dependabot.yml`,
  and [ADR-0015](docs/adr/0015-oss-cleanup-and-workspace-unification.md).
- Unified JS/TS/Svelte linting and formatting via `oxlint` and `oxfmt`
  (`.oxlintrc.json`, `.oxfmtrc.json`, `pnpm lint`, `pnpm lint:fix`, `pnpm fmt`),
  plus stricter Rust `[workspace.lints.clippy]` lints (`unimplemented`,
  `undocumented_unsafe_blocks`, `manual_let_else`, `inefficient_to_string`,
  `implicit_clone`).
- GitHub release artifact build-provenance attestations
  (`actions/attest-build-provenance`), explicit signing/verification matrix in
  `SECURITY.md` and release notes, and `arm64-v8a`-only default Android
  release builds (`-PaffluxAbis`) so `--mode release` skips unused `x86_64`
  compilation.
- Added Afflux app icon and transparent brand mark across Tauri desktop icons,
  system tray, desktop header UI & favicon, custom Windows NSIS/WiX installer
  artwork and bundle metadata, Android adaptive + Material You monochrome
  launcher icons, browser extension manifests, and `README.md`.
- Standardized package metadata (`authors`/`author`, `description`, `license`,
  `repository`, `homepage`, `bugs`, `readme`, `keywords`, `categories`) across
  [Cargo.toml](Cargo.toml), all workspace crates, all `package.json` manifests,
  and [tauri.conf.json](apps/desktop/src-tauri/tauri.conf.json).
- Hardened Firefox `updates.json` release publishing (`--tag` support on
  `ext-v*-rc.*` prereleases, skipping `gh-pages` updates on dry runs or
  prereleases, excluding `-rc` tags from `v*` carry-forward, and stricter
  digest/URL checks in `xtask release verify-updates`).
- Added `homepage_url` / Firefox `developer` metadata in the extension
  manifests, and extended `cargo xtask release validate-tag` to enforce
  `apps/desktop/package.json` version and Android `versionName` / monotonic
  `versionCode` alignment on `v*` releases.
- Cleaned up `deny.toml` by removing 5 unused license allowances and adding
  version-pinned `[bans.skip]` entries for transitive duplicate major versions.

### Fixed
- Removed invalid `android:maxSdkVersion="33"` from
  `android.permission.FOREGROUND_SERVICE` in `apps/android` (which caused
  `SecurityException` on Android 14+), sequenced `AffluxForegroundService`
  startup after `addDownload`/`resumeJob` commits, surfaced errors in the UI,
  added edge-to-edge `systemBarsPadding()`/`imePadding()`, and added an Android
  13+ `POST_NOTIFICATIONS` permission request.
- Set Android `compileSdk` to 37.1 for Compose BOM 2026.12.00, and disabled
  the Gradle configuration cache when Android lint runs.

## [0.1.0] - 2026-12-16

First engine/CLI release: checkpointed segmented HTTP engine with
dynamic tail-splitting, pause/resume/retry, hierarchical token-bucket speed
limits, proxy + IP-family transport profiles, sealed per-download request
headers, content-hash verification, `afflux-service` actor + IPC daemon
(`affluxd`), `afflux` CLI, exclusive data-dir locking, and self-hosted
extension updates.

## [0.0.3] - 2026-12-15 (extension only)

- Firefox `data_collection_permissions` declared
  (`browsingActivity`, `websiteContent`, `websiteActivity`); minimum
  Firefox raised to 140 (desktop) / 142 (Android).
- Published as unlisted Mozilla-signed XPI via GitHub Releases
  (`ext-v0.0.3`) with self-hosted `updates.json`.
