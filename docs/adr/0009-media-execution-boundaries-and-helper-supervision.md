# ADR-0009: Media Execution Boundaries and Helper Supervision

- **Status:** Accepted (Gate 8 qualification required in Phase 0)

## Context
Supporting video/audio sites and adaptive streams (`HLS`, `DASH`, `SABR`) natively in v1.0 adds major manifest, DRM-boundary, encryption, and extractor churn, while external helpers (`yt-dlp`, `FFmpeg`, `Deno`) introduce supply-chain, command-injection, and capability-mismatch risks (`I-11`).

## Decision
1. **v1.0 delegation:** Behind a replaceable `MediaBackend` trait in `crates/media`, delegate HLS, DASH, SABR, live streams, and site extraction to `yt-dlp` (desktop) and `youtubedl-android` (Android) for v1.0. Defer native HLS/DASH downloading to v1.x.
2. **Explicit capability reporting:** Jobs expose backend capability flags (pause/resume precision, progress granularity, `--limit-rate` fidelity) rather than claiming identical semantics across native HTTP and helper jobs.
3. **Safe URL refresh & fallback:** Retain partial data on expired media URLs only when representation equivalence is established; acquire exclusive staging ownership before falling back.
4. **Provenance & execution isolation:** Verify `yt-dlp` releases with an embedded public key against `SHA2-256SUMS.sig` + SHA-256 (never `yt-dlp -U`); pin `FFmpeg` + `Deno` versions/hashes per Afflux release and re-host `FFmpeg` binaries + exact corresponding source/build scripts. Execute helpers only by full path with isolated cwd/env, bounded output capture, process-tree cleanup, `--ffmpeg-location`, `--js-runtimes`, and `--ignore-config`.

## Alternatives Considered
- **Native M3U8/MPD engine in v1.0:** Delays v1.0 significantly and duplicates `yt-dlp` work on SABR/complex streams.

## Consequences
- Faster path to reliable v1.0 media grabbing with clean upgrade path to native HLS/DASH in v1.x.

## Validation Requirements
- Phase 0 Gate 8: Qualify pinned helper invocation, process cancellation/orphan cleanup, and `youtubedl-android` + QuickJS on real phones.
