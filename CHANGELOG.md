# Changelog

All notable changes are documented here. Format based on
[Keep a Changelog](https://keepachangelog.com/); versions follow the
project roadmap milestones (see [docs/Roadmap.md](docs/Roadmap.md)).

## [Unreleased]

### Added
- 100-kill qualification suite (env-gated `AFFLUX_KILL_SUITE=1`, dedicated
  CI job) with deterministic engine failpoints: transfer kills at seeded
  progress points, sync/commit/finalize window exits, cross-volume
  publication, and retry-path kills — all resuming to byte-exact files.
- Gate-style guards around releases: tag/version consistency, RC tags,
  artifact verification, SHA256SUMS, apksigner certificate pinning.

### Fixed
- Finalization can no longer overwrite an existing destination (atomic
  no-clobber publish; cross-volume copy via verified temp file).
- Resume validates that the staging file physically supports persisted
  checkpoints (deleted/truncated `.part` restarts instead of fabricating
  zero-filled committed ranges).
- `finalize_intent` outcomes map strictly: only explicit `Complete`
  reports success.
- Browser handoff no longer accepts captures without a durable Afflux job;
  the native host rejects instead of auto-accepting when `affluxd` is absent.
- Android release signing env-var alignment (Gradle/script/workflow) so
  release APKs are actually signed in CI.

## [0.1.0] - TBD

First engine/CLI release (in progress): checkpointed segmented HTTP
engine with resume/pause/retry, token-bucket speed limits, content-hash
verification, service actor + IPC daemon (`affluxd`), `afflux` CLI,
exclusive data-dir locking, and self-hosted extension updates.

## [0.0.3] - 2026-12-15 (extension only)

- Firefox `data_collection_permissions` declared
  (`browsingActivity`, `websiteContent`, `websiteActivity`); minimum
  Firefox raised to 140 (desktop) / 142 (Android).
- Published as unlisted Mozilla-signed XPI via GitHub Releases
  (`ext-v0.0.3`) with self-hosted `updates.json`.
