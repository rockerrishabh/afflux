# ADR-0015: Open-Source Cleanup, Workspace Unification, and Rust Tooling

- **Status:** Accepted (2026-12-18 cleanup & architecture pass)

## Context
Following `v0.1.0` and `ext-v0.1.0`, the repository still contained Phase-0
scaffolding (`affluxd-probe`, `handle_ipc_stream`, Android Gate 6/7/8/9 UI and
`AffluxUserInitiatedJobService`), duplicated `JobState` formatting and CLI
direct-mode download orchestration, three files approaching the 1,000-line
guardrail (`repo.rs`, `service/lib.rs`, `core/http.rs`), an isolated
`apps/desktop/src-tauri` Cargo workspace bypassed by root `fmt`/`cargo-deny`,
mixed `.ps1`/`.py` developer scripts (one with a hardcoded local path), and
partial CI/release coverage for the desktop app.

## Decision
1. **Remove Phase-0 scaffolding:** delete `affluxd-probe`, `handle_ipc_stream`,
   and the Android Gate 6/7/8/9 UI/checkpoint harness; migrate `autolaunch`
   tests to real `serve_ipc_endpoint` and rename gate-numbered test files and
   functions by capability/invariant.
2. **Unify the Cargo workspace:** include `apps/desktop/src-tauri` (`afflux-desktop`)
   and `xtask` in the root `Cargo.toml`, keeping `default-members` headless so
   bare `cargo check/test` never requires WebKit/WebView2 system libraries.
3. **Pure-Rust tooling (`xtask` + CLI):** replace `scripts/*.py` and
   `scripts/*.ps1` with `cargo xtask` (`check-guardrails`, `build-android`,
   `init-android-keystore`, `release`) and move browser native-messaging
   registration into `afflux native-host install` (`crates/native-host/src/install.rs`).
4. **Module & boundary cleanup:** centralize `JobState`/`CollisionPolicy`
   string codecs in `crates/domain`; split `store/repo.rs`, `service/lib.rs`,
   and `core/http.rs` by responsibility; route CLI direct fallback and
   `affluxd --once` through `ServiceHandle` (`afflux-service`).
5. **CI, pnpm workspace & OSS hygiene:** replace npm with a unified `pnpm`
   workspace (`pnpm-workspace.yaml` + root `package.json` monorepo scripts),
   add `concurrency` groups, Windows + Linux desktop CI/tests and Tauri release
   bundles, `.github/dependabot.yml`, `CODE_OF_CONDUCT.md`,
   `.github/PULL_REQUEST_TEMPLATE.md`, and refreshed docs.

## Consequences
- Single `Cargo.lock`, unified `cargo fmt --all`, `cargo deny check`, and
  guardrail boundary enforcement across every Rust crate including Desktop.
- Zero Python/PowerShell script maintenance; end users get cross-platform
  native-host installation directly in `afflux`.
- All download execution paths (daemon, CLI fallback, desktop, Android) share
  one `afflux-service` implementation.
