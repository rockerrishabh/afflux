# Contributing to Afflux

Afflux is licensed under **GPL-3.0-only**. All contributions must be compatible
with `GPL-3.0-only`, and contributors agree to follow the
[Code of Conduct](CODE_OF_CONDUCT.md).

## Architecture and Guardrails

Before contributing, read [docs/Roadmap.md](docs/Roadmap.md),
[docs/Architecture.md](docs/Architecture.md), and the decision records in
[docs/adr/](docs/adr/).

Key rules enforced in CI:
1. **Lean workspace boundaries:** `crates/domain` has zero Tokio, SQLite, Tauri, reqwest, or UniFFI dependencies. `crates/service` never depends on UI or FFI frameworks. `afflux-desktop` goes through `afflux-service`/`afflux-ipc` rather than importing `afflux-core` or `afflux-store` directly.
2. **File size ratchet:** Production Rust files stay under 1,000 lines (split by responsibility, never mechanically). Generated files and tests are excluded.
3. **Invariant coverage:** Changes touching transfer state, HTTP validation, segment leases, checkpoints, finalization, secrets, or browser handoff must preserve invariants `I-01`..`I-15`.
4. **License compliance:** `cargo deny check` must pass; all Rust, npm, Gradle, and bundled binary licenses must remain compatible with `GPL-3.0-only`.

## Local Checks

From the repository root (after `pnpm install`):
```sh
pnpm check             # fmt:check, lint (clippy + oxlint), JS/TS typecheck + tests, guardrails, cargo-deny
pnpm fmt               # format Rust + JS/TS/Svelte/JSON
pnpm lint              # run Clippy + Oxlint
pnpm test              # headless Rust tests + WebExtension tests
pnpm check:desktop     # Desktop Svelte/TS check/build + Tauri clippy
pnpm test:desktop      # Desktop UI build + Tauri Rust tests
pnpm build:ext         # build Chromium & Firefox extension bundles
pnpm build:android     # Android JNI, UniFFI, lint, Kotlin unit tests & Debug APKs
```

Underlying commands if running tools individually:
```sh
cargo fmt --all -- --check
cargo clippy --workspace --exclude afflux-desktop --all-targets -- -D warnings
cargo test --workspace --exclude afflux-desktop
cargo test -p xtask
cargo deny check
cargo xtask check-guardrails
```
