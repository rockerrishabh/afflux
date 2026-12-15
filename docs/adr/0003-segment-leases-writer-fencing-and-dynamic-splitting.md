# ADR-0003: Segment Leases, Writer Fencing, and Dynamic Splitting

- **Status:** Accepted (Fencing proof required in Phase 0 Gate 2)

## Context
Concurrent segment workers buffer network chunks asynchronously before submitting writes. Instructing a worker to stop at a new split offset without fencing can allow buffered writes from the old worker to cross the split boundary and overwrite bytes owned by the new worker (`I-01`, `I-02`).

## Decision
1. Model all segments as half-open ranges `[start, end_exclusive)` governed by explicit leases (`download_id`, `segment_id`, `generation`, `start`, `end_exclusive`, `committed_cursor`).
2. Tag every write message with `(download_id, segment_id, generation, offset)` and reject stale generations or out-of-range writes inside the writer thread.
3. **Static-first rollout:** Implement and verify fixed-range static segmentation before enabling dynamic segment splitting.
4. When splitting dynamically: choose a split point strictly ahead of buffered/acknowledged progress, fence the original lease at the writer first, account for buffered bytes, atomically persist the updated layout, and only then admit the new worker.

## Alternatives Considered
- **Per-segment temporary files concatenated on completion:** Requires up to 2x disk space and an expensive final merge pass for large files.
- **Unfenced cooperative cancellation:** Vulnerable to in-flight buffered chunk races across split boundaries.

## Consequences
- Eliminates segment overlap and stale-worker corruption by construction.
- Delays dynamic splitting slightly until static segmentation passes all correctness invariants.

## Validation Requirements
- Phase 0 Gate 2 & Phase 1: Property-based interval coverage tests and fault-injected writer tests proving stale/out-of-range writes are rejected.
