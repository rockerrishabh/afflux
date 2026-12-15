# ADR-0012: Qualification Evidence and Release Gates

- **Status:** Accepted

## Context
Large multi-platform projects fail when Phase 1 begins on unverified platform assumptions, when random stress tests mask deterministic boundary bugs, or when maintainability erodes before v1.0.

## Decision
1. **Phase 0 exit gate:** No full Phase 1 implementation until all 11 Phase 0 feasibility and architecture gates pass with recorded evidence.
2. **Incremental milestones:** Ship `v0.1`–`v1.0` incrementally while deferring native HLS/DASH, archive extraction, ZIP preview, live stream scheduling, full PAC, post-download scripts/shutdown, Android built-in browser, and quotas to v1.x.
3. **Layered verification & invariants (`I-01`..`I-15`):** Combine unit, property-based, `testserver/` integration, deterministic stage fault-injection/crash recovery, fuzzing, real browser/Android hardware tests, and split performance/memory benchmarks (`<= 40 MiB` headless idle, `<= 100 MiB` headless active, `<= 150 MiB` tray, `<= 300 MiB` window open, `>= 90%` baseline throughput, 5,000 smooth jobs).
4. **Repository guardrails from commit 1:** Lean crate creation, `GPL-3.0-only` + `cargo-deny` license audits, CI dependency boundary checks, responsibility-based modules, and a 1,000-line production-file ratchet (with documented exceptions, excluding generated/test files).

## Alternatives Considered
- **Monolithic v1.0 build and ad-hoc 100-kill testing alone:** Hides deterministic persistence bugs and delays feedback until too late.

## Consequences
- Front-loads risk elimination in Phase 0 and keeps every milestone shippable and verifiable.

## Validation Requirements
- Phase 0 Gate 11: CI green across Windows, Linux, macOS (build/test), Android, and extensions, enforcing lint, license, dependency, and ratchet rules from the first commit.
