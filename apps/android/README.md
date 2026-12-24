# Afflux Android

Layout today (Chapter 6 spike):

```text
apps/android/
  rust/       afflux-android UniFFI bridge (cdylib + rlib, proc-macro API)
  app/        minimal Gradle app (plain Activity spike UI; Compose in Chapter 8)
  settings.gradle.kts / build.gradle.kts / gradle wrapper (Gradle 9.9.4, AGP 9.5.0)
```

## Building the spike

Prereqs: JDK 21 (`JAVA_HOME`), Android SDK 35 + NDK 30, `cargo-ndk`, targets
`aarch64-linux-android` + `x86_64-linux-android` installed.

```powershell
# 1. Rust libraries (debug build is used for binding generation)
$env:ANDROID_NDK_HOME = "<sdk>/ndk/30.0.16138531"
cargo ndk -t arm64-v8a -t x86_64 build -p afflux-android

# 2. Kotlin bindings from the unstripped debug .so (generated file is committed)
cargo run -p afflux-android --features bindgen --bin uniffi-bindgen -- generate `
  --library target/aarch64-linux-android/debug/libafflux_android.so `
  --language kotlin --out-dir apps/android/app/src/main/java

# 3. Release .so (workspace profile strips symbols), copied into jniLibs (gitignored)
cargo ndk -t arm64-v8a -t x86_64 build -p afflux-android --release
# copy target/<abi>/release/libafflux_android.so to app/src/main/jniLibs/<abi>/ and llvm-strip it

# 4. APK (wrapper pins Gradle 9.9.4; run on JDK 21)
cd apps/android
./gradlew assembleDebug
adb install -r app/build/outputs/apk/debug/app-debug.apk
```

Device validation (Motorola Edge 30 Pro, Android 14/API 34, validated 2026-12-24):

```powershell
adb shell am start -W -n io.afflux.android/.MainActivity --es autostart https  # HTTPS download via AffluxTls.initNative + engine
adb shell am start -W -n io.afflux.android/.MainActivity --es autostart uidt   # UserInitiatedDataTransfer job -> engine download
adb shell run-as io.afflux.android ls -l files/afflux/downloads/
```

Both paths completed `https://proof.ovh.net/files/1Mb.dat` (1,048,576 bytes);
the pulled file's SHA-256 matched the origin exactly
(`30E14955EBF1352266DC2FF8067E68104607E750ABB9D3B36582B8AF909FCB58`).
UIDT requires the app to be visible when scheduled plus the
`RUN_USER_INITIATED_JOBS` and `ACCESS_NETWORK_STATE` permissions (both
declared in the manifest). There is no `JobService.onTimeout` in the API 35
stub — quota expiry surfaces through `onStopJob`, which returns `true` to
reschedule.

Not in this spike: the `yt-dlp`/`yt-dlp-ejs`/QuickJS on-device call from the
Chapter 6 roadmap bullet — the Rust `media` engine (HLS/DASH + paired
`yt-dlp`/`yt-dlp-ejs`/QuickJS/`ffmpeg` `SidecarManifest`) landed in Chapter 7,
while Android `full` flavor Python packaging and on-device extraction land in
Chapter 8. Also note `afflux-core`'s HTTP client currently
uses reqwest's bundled WebPKI roots; `AffluxTls.initNative` registers the
platform verifier as required by the roadmap, and switching the client to
native roots is a future core change (core must stay Android-free).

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
