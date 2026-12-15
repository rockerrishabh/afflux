# ADR-0013: Cleanup Pass Decisions (Locking, Finalize, Stalls, Toolchain, Release)

- **Status:** Accepted (2026-12-15 grill-me sweep; implemented same day)

## Context
Phase 0 left several latent gaps: the standalone CLI never took the Phase 0-proven data-dir lock, a single poisoned finalization intent could brick every CLI command via `reconcile`, finalize assumed staging and destination share a volume, downloads had no stall timeouts, CI floated on `stable`/`-latest` runners despite a declared MSRV, release was a manual AMO-upload + hand-cut GitHub release (with a placeholder hash in `updates.json`), and guardrail/build scripts were duplicated as `.ps1`/`.sh` pairs.

## Decision
1. **Locking:** mutating CLI commands and `affluxd` hold the exclusive `DataDirLock` from `crates/ipc` (non-blocking `try_lock`); read-only `list` stays lock-free. A second mutating process fails cleanly with `AlreadyOwned`. Cross-process `pause` of a running in-process download is therefore rejected by the lock rather than silently overwritten.
2. **Reconcile:** finalization failures are quarantined (warn to stderr, intent left `Finalizing` for later retry) instead of propagating and bricking all commands.
3. **Finalize:** `rename` first; on `CrossesDevices`, copy staging to destination, verify length/hash, then delete staging. Hash verification streams instead of loading the whole file.
4. **Stalls:** 30s stall timeout (connect, response headers, and per-chunk gaps) aborts the segment as `EngineError::Stalled`; the job transitions to `Failed` with durable checkpoints intact for `resume`. Backoff/in-place retries remain future Phase 1 work; throttle-exclusion of stall clocks arrives with token buckets.
5. **Toolchain:** CI pins Rust `1.100.1` (local stable) plus a dedicated `1.89.0` MSRV check job; Windows/macOS runners pinned (`windows-2025`, `macos-26`).
6. **Scripts:** single Python implementations (`scripts/check_guardrails.py`, `scripts/build_android.py`); `.ps1`/`.sh` duplicates deleted.
7. **Release:** tag-driven `.github/workflows/release.yml` — `ext-v*` signs the extension via AMO (unlisted) and publishes XPI + generated `updates.json`; `v*` publishes CLI binaries and (when keystore secrets are present) the signed Android APK. Version consistency between tag and workspace/manifest versions is enforced in-workflow.

## Alternatives Considered
- **Fail-fast reconcile** (rejected): one unfinalizable download (locked file, missing parent) permanently disables the CLI.
- **Stage beside destination** (rejected for now): cross-volume copy-fallback keeps the data-dir staging contract; revisit if copy cost matters at scale.
- **Keep `affluxd-probe`** (accepted deviation from the original delete vote): it is currently the only IPC server binary; the Gate 5 breakaway/autolaunch e2e test and native-host forwarding depend on it. Deletion is deferred until `affluxd` serves IPC (service actor slice).

## Consequences
- Concurrent-owner races and poison-pill intents become clean errors/warnings instead of corruption or deadlock.
- Cross-volume destinations (e.g. Downloads on `D:`) finalize correctly.
- CI is reproducible and MSRV drift is caught; releases become repeatable once the listed secrets are added.

## Validation Requirements
- CLI e2e: second mutating process rejected while a download runs; poisoned intent quarantined (`list` succeeds); kill → resume still completes.
- Core integration: stall abort marks `Failed` with checkpoint intact and resume completes; finalize publishes staging→destination.
- `scripts/check_guardrails.py` passes; workspace tests + clippy `-D warnings` green; MSRV job green at `1.89.0`.

## Revisit Triggers
- MSRV job red on new std APIs (raise `rust-version` or gate the API).
- Service-actor/IPC design requires cross-process pause of running jobs (engine must poll DB/cancel state).
- First automated release failure (signing secrets, runner image drift).
- `affluxd` serves IPC natively (delete `affluxd-probe` then).
