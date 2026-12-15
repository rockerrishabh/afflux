# ADR-0004: Crash-Safe Checkpoint and Finalization Protocol

- **Status:** Accepted (Deterministic crash & reconciliation tests required in Phase 0 Gate 3)

## Context
OS page-cache writes, sparse preallocation, SQLite commits, and filesystem renames do not form a single atomic transaction. Advancing DB progress ahead of `sync_data()`, treating sparse file size as valid data, or blindly overwriting destinations on restart causes corruption or data loss (`I-03`, `I-06`, `I-07`, `I-15`).

## Decision
1. **Four-cursor invariant:** Track per-segment $C_{\mathrm{db}} \le C_{\mathrm{synced}} \le C_{\mathrm{written}} \le C_{\mathrm{received}}$.
2. **Dedicated writer thread:** Use a byte-bounded queue (16–32 MiB global budget) performing `write_all_at` (Unix) or `seek_write` loop (Windows sparse files after free-space check).
3. **Writer barrier:** One progress coordinator snapshots durable cursors after `sync_data()` succeeds and commits all segment cursors for the job in one SQLite transaction (`WAL`, `synchronous=FULL`). Committed cursors never move backwards within a generation.
4. **Finalization intents & startup reconciliation:** Persist a `finalization_intents` record (generation, temp identity, target directory, expected length, digest, collision policy) before publication (`sync` -> verify digest -> `finalizing` -> publish -> `complete`). Reconcile interrupted `finalizing` states on startup using the 5-case reconciliation table (never clobbering unrelated files).

## Alternatives Considered
- **Sidecar binary bitmap journal beside `.part`:** Duplicates crash-recovery logic alongside SQLite and risks split-brain state.
- **Periodic SQLite commits without `sync_data()` barrier:** Vulnerable to zero-filled gaps after sudden power loss.

## Consequences
- Sudden power cuts roll back only to the last `sync_data()`-verified SQLite checkpoint.
- Startup deterministically resolves interrupted renames or enters `DestinationConflict`.

## Validation Requirements
- Phase 0 Gate 3 & Phase 1: Deterministic interruption at every persistence boundary, 100-kill test, and a power-cut simulation test that discards unsynced writes.
