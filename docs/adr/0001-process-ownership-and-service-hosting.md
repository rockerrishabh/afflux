# ADR-0001: Process Ownership and Service Hosting

- **Status:** Accepted (Desktop auto-launch breakaway conditional on Phase 0 Gate 4 & 5)

## Context
Afflux serves a desktop UI (Tauri 2 + Svelte 5), a CLI (`afflux`), a browser native messaging host (`native-host`), an Android app, and a future headless daemon (`affluxd`). Allowing multiple processes to write to SQLite or `.part` files concurrently causes database locking failures and silent file corruption.

## Decision
1. **Single-owner data directory:** Exactly one process owns the SQLite database and active `.part`/staging files at a time, enforced via an exclusive OS file lock in the data directory (`I-08`).
2. **Embedded desktop service:** `apps/desktop` embeds `crates/service` and owns the system tray, destroying the WebView when closed to tray to stay within the 150 MiB working-set budget.
3. **Headless reuse:** `affluxd` lives in `crates/cli` alongside `afflux`, reusing `crates/service` for Phase 1 standalone runs and Phase 8 server/Docker mode.
4. **Auto-launch & Windows breakaway:** `afflux` and `native-host` launch `apps/desktop` hidden in the tray if no IPC server is reachable. On Windows, `native-host` uses `CREATE_BREAKAWAY_FROM_JOB`, falling back to browser download if the parent Job Object denies breakaway.

## Alternatives Considered
- **Always-separate daemon (`affluxd`) from Day 1:** Complicates installer/portable lifecycles, update coordination, and Android parity while still needing a GUI tray process.
- **In-process only without IPC:** Breaks CLI and browser extension capture.

## Consequences
- Zero version skew between desktop UI and `service`.
- Windows parent job-object restrictions cannot be assumed soluble without a Windows Service; browser fallback remains mandatory.

## Validation Requirements
- Phase 0 Gate 4 & 5: Test concurrent startup lock contention, owner exit, native-host termination, and breakaway-denied fallback on Windows.
