# Afflux Android

This directory will hold the Kotlin + Jetpack Compose Gradle project (`settings.gradle.kts`, `app/`) alongside the Rust UniFFI bridge in `rust/`.

## Key Architecture Decisions

- **UI:** Kotlin + Jetpack Compose (Material 3, Material You, Dark, AMOLED).
- **Bridge:** `rust/` (`afflux-android`, `cdylib` + `rlib`), proc-macro UniFFI (no `.udl`). Always generate Kotlin bindings from an **unstripped debug `.so`**, ship the stripped release `.so`.
- **Background work:**
  - User-initiated active downloads: Android 14+ **User-Initiated Data Transfer (UIDT) jobs** (scheduled while app is visible) with `onTimeout` handling (avoids Android 15's 6-hour-in-24 `dataSync` foreground service limit).
  - Scheduled queues / post-reboot resume: **WorkManager** (~10-minute ordinary execution limit — prompt user via notification to promote long transfers to UIDT).
- **TLS:** `rustls-platform-verifier` requires the version-matched `rustls-platform-verifier-android` JVM AAR in `app/build.gradle.kts`.
- **Flavors:** `lite` (lean APK) and `full` (bundles Python, pinned recent QuickJS, trimmed `ffmpeg`; updates `yt-dlp` + `yt-dlp-ejs` together).
- **Built-in browser:** system `WebView` behind a `BrowserEngine` interface with all 6 planned mitigations (`ServiceWorkerController`, safe probe heuristics, manifest/segment capture over `blob:`, `DownloadListener` header/cookie handoff, basic empty-response ad blocking, Custom Tabs OAuth handoff).

## Release Keystore & Developer Verification (Chapter 0)

Generate the release keystore **before** claiming the Android package name (required for Google's January 2027 global developer verification, including sideloaded apps):

```powershell
New-Item -ItemType Directory -Force "$HOME\afflux-keys" | Out-Null
keytool -genkeypair -v -keystore "$HOME\afflux-keys\afflux-release.jks" -alias afflux -keyalg RSA -keysize 4096 -validity 10000
keytool -list -v -keystore "$HOME\afflux-keys\afflux-release.jks" -alias afflux
```

Store and back up `afflux-release.jks` strictly **outside this repository** (`*.jks` is also gitignored as a safety net).
