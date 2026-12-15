# ADR-0006: Service State Machine and IPC Contract

- **Status:** Accepted

## Context
With desktop UI, CLI, native-host, Android, and future remote clients interacting concurrently, allowing workers, UI handlers, or callbacks to write directly to SQLite creates race conditions, stale-command mutations, and inconsistent snapshots (`I-14`).

## Decision
1. **Authoritative service actor:** A single actor in `crates/service` owns all job-state transitions, validates commands against current state, increments `generation` on every transfer restart, rejects stale worker/IPC results, coalesces progress events, and serializes DB writes through one dedicated blocking SQLite connection.
2. **Explicit job states:** Model `Queued`, `Probing`, `Downloading`, `Verifying`, `Finalizing`, `Complete`, `Pausing`, `Paused`, `RetryScheduled`, `WaitingForCredentials`, `WaitingForNetwork`, `DestinationConflict`, and `Failed` (plus Android OS eligibility states per ADR-0011).
3. **Typed local IPC (`crates/ipc`):** Named pipe (Windows) / Unix domain socket (Linux/macOS), current-user scoped, protocol-version checked, supporting full snapshot fetch + event stream resumption on reconnect.

## Alternatives Considered
- **Shared SQLite pool mutated directly by worker tasks and UI commands:** Encourages lock contention and stale-generation state corruption.
- **Per-chunk UI progress events:** Saturates IPC and causes UI stalls with 5,000 list entries.

## Consequences
- Deterministic state transitions and clean separation between `crates/service` and platform UIs.

## Validation Requirements
- Phase 1: State-transition unit tests, stale-generation IPC rejection tests (`I-14`), and 5,000-entry coalesced snapshot benchmarks.
