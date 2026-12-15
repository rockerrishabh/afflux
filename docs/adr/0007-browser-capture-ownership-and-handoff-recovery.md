# ADR-0007: Browser Capture Ownership and Handoff Recovery

- **Status:** Accepted (Handoff race & distribution checks required in Phase 0 Gate 5 & 10)

## Context
Handing off an active browser download to a desktop process involves two independently crashing systems (browser service worker and Afflux native host/service). Canceling too early loses downloads; naive retries create duplicates; arbitrary `POST` replay can trigger unintended server side effects.

## Decision
1. **Capture matrix (P0-06):** Evaluate eligibility before pausing. Capture public/authenticated/redirected `GET` downloads (and conditional expiring `GET`s); leave `POST`, one-time tokens, `blob:`, `data:`, and unknown/unsupported schemes to the browser in v1.0.
2. **Explicit handoff state machine (`I-09`):** Record handoff intent (without persisting credentials) -> pause & verify browser state -> Afflux persists provisional job with `handoff_id` -> cancel browser download only after durable acknowledgement -> commit Afflux ownership. On error or ~10s timeout, reconcile by resuming the browser download (or retaining if finished) and aborting the provisional Afflux job. Never claim impossible cross-process exactly-once delivery; prioritize preserving the user's download.
3. **Store-free distribution:** Chromium uses manual Developer-mode unpacked loading with a fixed `key` (not treated as cryptographic proof) and reload prompt after updates; Firefox uses an unlisted Mozilla-signed `.xpi` with permanent HTTPS `updates.json`.

## Alternatives Considered
- **Extension-side retry queue storing cookies/POST bodies:** Risks credential exposure and expired tokens.
- **Automatic `POST` body capture/replay:** Risks executing non-idempotent server actions twice.

## Consequences
- No silent download loss during extension restarts or failed auto-launch.
- Chromium install is explicitly documented as manual Developer mode.

## Validation Requirements
- Phase 0 Gate 5: Test real Chrome and Firefox capture, pause/cancel races, lost acks, service-worker restart recovery, and breakaway-denied fallback.
