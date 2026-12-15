# Contributing to Afflux

Afflux is licensed under **GPL-3.0-only**. All contributions must be compatible with GPL-3.0-only.

## Architecture and Guardrails

Before contributing, read [docs/Roadmap.md](docs/Roadmap.md), [docs/Architecture.md](docs/Architecture.md), and the decision records in [docs/adr/](docs/adr/).

Key rules enforced in CI:
1. **Lean workspace boundaries:** `crates/domain` has zero Tokio, SQLite, Tauri, or UniFFI dependencies. `crates/service` never depends on UI or FFI frameworks.
2. **File size ratchet:** Production source files should stay under 1,000 lines (split by responsibility, never mechanically). Generated files and tests are excluded.
3. **Invariant coverage:** Changes touching transfer state, HTTP validation, segment leases, checkpoints, finalization, secrets, or browser handoff must preserve invariants `I-01`..`I-15`.
4. **License compliance:** `cargo deny check` must pass; all Rust, npm, Gradle, and bundled binary licenses must remain compatible with `GPL-3.0-only`.

## Local Checks

```powershell
cargo fmt --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo deny check
pwsh -File scripts/check_guardrails.ps1
```
