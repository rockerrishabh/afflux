# ADR-0014: Release Sequencing and Phase 1 Completion

- **Status:** Accepted (2026-12-16 grill-me session, MCQ rounds 1–3)

## Context
`v0.1.0-rc.1` proved the automated release pipeline (binaries for
Win/Linux/macOS, fingerprint-verified signed APK, checksums, update
continuity) but was tagged before the remaining Phase 1 items. The next
decision was whether to finalize `0.1.0` immediately or complete Phase 1
first.

## Decision
1. **Final `0.1.0` waits for completeness** (no fixed date): the four
   remaining Phase 1 items land before final tags, in this order —
   dedicated SQLite writer → transport profiles → dynamic segmentation →
   GitHub Pages updates hosting.
2. **Dedicated writer design:** actor-commit channel. Engine tasks keep
   their `FencedWriter` sync barriers but send cursor snapshots to the
   service actor, which commits them through its single Store connection.
   Per-task DB connections are retired.
3. **Transport profiles (full scope):** HTTP/HTTPS/SOCKS5 + system proxy
   env, IPv4/IPv6 selection, per-profile client caching, and
   per-download credential contexts (Basic/Bearer/custom headers)
   persisted encrypted via the OS keychain (`crates/store`).
4. **Dynamic segmentation:** split-on-complete only — when a segment
   finishes early, split the largest remaining lease (existing fenced
   `SegmentLease::split`). No wholesale work-queue replacement.
5. **Updates hosting:** `updates.json` moves to GitHub Pages
   (`/firefox/updates.json`, published by the ext workflow to the
   `gh-pages` branch); release-asset carry-forward remains the fallback
   during transition. Extension `update_url` switches in `ext-v0.1.0`.
6. **Tagging sequence:** `ext-v0.1.0` first (proves in-workflow AMO
   signing on a version-only bump), then `v0.1.0` the same day.
   `v0.1.0-rc.1` tag + prerelease are deleted at final time.
7. **Evidence gate:** because the writer refactor changes the checkpoint
   path, the 100-kill suite must pass on the exact final HEAD
   (dispatched run) before tagging — rc-era results do not count.
8. **Versions stay unified:** one version number across workspace,
   extension, and Android (`0.1.0`).

## Alternatives Considered
- Ship final now, defer the four items to 0.1.x (rejected by user:
  completeness over speed; the rc already de-risks the pipeline).
- Full work-queue dynamic segmentation (rejected: split-on-complete
  captures most benefit within proven invariants).
- Keep per-task SQLite connections (rejected: single-writer ownership is
  an Architecture invariant; the actor-commit channel achieves it with a
  small core change).

## Consequences
- Final release is later but lands with the documented Phase 1 surface
  actually true (proxies/credentials, dynamic ranges, single-writer).
- The writer refactor invalidates prior kill-suite evidence by
  construction; the pre-tag suite run is mandatory.

## Revisit Triggers
- Writer refactor turns up checkpoint-ordering regressions in the suite.
- Keychain unavailable in headless daemon contexts (fall back to
  in-memory credentials + loud warning).
- Pages source-branch enablement blocked by repo settings (fall back to
  asset carry-forward indefinitely).

## Addendum (2026-12-16): real-app sequencing

The blocker list above is split for execution: **writer + coalesced
events land first** (the shared service API both UIs consume), desktop
thin UI follows, Android thin UI in the same milestone, and
transport/dynamic/Pages land before the final tags but after app work
starts. Hosting is in-process per ADR-0001/0011 (Tauri hosts the service;
daemon IPC remains for CLI/headless). Event semantics: progress ticks
are lossy/coalesced under backpressure; lifecycle transitions are
reliable and never dropped. If the desktop thin slice is not in daily
use within six weeks of the events slice, Android UI pauses back to
gate-harness maintenance until desktop passes its daily-driver gate.
Estimate: full Phase 2 matrix in 3–4 months at solo pace. The final-tag
kill-suite gate (decision 7) is unchanged.

Desktop thin slice + tray and the Android thin UI (service hosted in
FFI, downloads under a dataSync foreground service) have since landed.

## Addendum (2026-12-16): transport profiles slice A

Transport landed as slice A: proxy URL + validated request headers on
the service `RetryPolicy`, configured via env (`AFFLUX_PROXY_URL`,
`AFFLUX_REQUEST_HEADERS` as a JSON `[name, value]` array) for daemon,
desktop, and direct CLI alike; applied identically to probes, ranged
segments, and the HTTP/2 fallback client. Credentials may ride in the
proxy URL userinfo or header values and are kept in memory only in this
slice — encrypted persistence in the OS keychain (ADR-0008) and IP-family
selection (reqwest exposes no direct toggle) remain follow-ups and must
still land before/around the final tags per decision 2 above. System
proxy env vars are deliberately not consulted implicitly: a configured
transport profile is explicit.

## Addendum (2026-12-16): Pages updates hosting landed

Extension `updates.json` is now published to the `gh-pages` branch by
the release workflow on every `ext-v*` tag and served from
`https://rockerrishabh.github.io/afflux/updates.json` (Pages source:
`gh-pages` branch, status built; branch seeded with the live 0.0.3
manifest). The Firefox `update_url` points there from extension 0.1.0.
The release-asset carry-forward is retained until 0.1.0 is adopted,
since 0.0.3 installs still poll `releases/latest/download/updates.json`.
Dynamic segmentation (split-on-complete) has also landed, as have
keychain/file credential persistence for per-download headers and
IP-family selection (`AFFLUX_IP_FAMILY=any|ipv4|ipv6`, implemented via
local-bind pinning). Remaining pre-final item: the full kill-suite
rerun on final HEAD (decision 7).
