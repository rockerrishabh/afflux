# ADR-0011: Android Execution Lifecycle

- **Status:** Accepted (UIDT swipe-away, 30s SQLite checkpoint under screen-off/Airplane Mode & `youtubedl-android` qualified on real phone; multi-brand network-switch & OS-budget tests remain for Phase 5)

## Context
Mobile OS background execution is strictly constrained: swiping an app from Recents destroys Activities, Android 14+ UIDT jobs have eligibility/network conditions, and Android 15 restricts `dataSync` foreground services to 6 hours per 24 hours and limits `BOOT_COMPLETED` launches.

## Decision
1. Commit to **Kotlin + Jetpack Compose + UniFFI (`crates/android-ffi`)** from Phase 0 instead of testing Tauri WebView on Android.
2. Host `crates/service` inside an Android `JobService` (UIDT on Android 14+) / `ForegroundService` (older versions) with no `Activity` dependency.
3. Model Android OS scheduling constraints directly in job states: `WaitingForOsExecutionPermission`, `PausedByOs`, `InterruptedByProcessDeath`, `WaitingForUserInteraction`, `WaitingForStoragePermission`, and `ForegroundBudgetExhausted`.
4. Qualify `youtubedl-android:0.18.1` (`minSdk = 28` for UniFFI `Reference.reachabilityFence`, `targetSdk = 37`, QuickJS, `UpdateChannel._STABLE` on-device `yt-dlp` updates, `ACCESS_NETWORK_STATE` for UIDT connectivity constraints) and complete Android Developer verification registration early in Phase 0.

## Alternatives Considered
- **Tauri 2 Android WebView first:** Duplicates Kotlin integration work (`JobService`, SAF, notifications, `youtubedl-android`) while adding WebView lifecycle fragility.

## Consequences
- Maintains two UI codebases (Svelte 5 desktop, Compose Android) while sharing 100% of transfer, queue, and persistence semantics in Rust.

## Validation Requirements
- **Phase 0 Gate 6 & 8 (Observed on real phone):** Rust `AndroidEngine` + Android 14+ UIDT `JobService` (`RESULT_SUCCESS`) survived swiping the app from Recents and completed 15/15 ticks (`gate6-status.txt`); `youtubedl-android:0.18.1` updated `yt-dlp` from `2025.11.12` to `2026.12.12` (`update=DONE`) and downloaded `30,073,110` bytes. **2026-12-15 (Motorola Edge 30 Pro):** the 30-tick SQLite-checkpoint harness completed 30/30 ticks (`gen=1, drops=0`; pulled DB `gate6_checkpoint='30|30|1|0|complete'`, WAL `integrity_check=ok`) with the screen locked (power-button off/on at 15:54:51/15:55:04) and Airplane Mode ON (15:54:57) mid-run, JobScheduler `3x successful_finish` (no canceled/constraints stops), and the checkpoint intact across repeated swipe-away kills/relaunches (PIDs 10489→11390→12180→14331→15115). Screen-off/Airplane did not stop the UIDT job, so no `onStopJob` pause-resume occurred on device; that path is covered by `AndroidEngine` checkpoint-reopen tests.
- **Remaining (Phase 5):** Screen-off long transfers, network switches, on-device OS-preemption (`onStopJob`) pause/resume, and multi-brand validation across at least three phone brands.
