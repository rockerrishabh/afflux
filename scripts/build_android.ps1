param(
    [ValidateSet("debug", "release")]
    [string]$Mode = "debug",
    [string[]]$Abis = @("arm64-v8a", "x86_64"),
    [switch]$SkipRust,
    [switch]$Lint,
    [switch]$Install,
    [switch]$AllowUnsigned,
    [string]$NdkVersion = ""
)

$ErrorActionPreference = "Stop"

$repoRoot = Split-Path -Parent $PSScriptRoot
$androidDir = Join-Path $repoRoot "apps\android"
$jniLibsDir = Join-Path $androidDir "app\src\main\jniLibs"
$kotlinOutDir = Join-Path $androidDir "app\src\main\java"
$keystorePropsPath = Join-Path $androidDir "keystore.properties"

if ($Mode -eq "release" -and -not $AllowUnsigned) {
    $hasEnvSigning = (
        -not [string]::IsNullOrWhiteSpace($env:AFFLUX_KEYSTORE_PATH) -and
        -not [string]::IsNullOrWhiteSpace($env:AFFLUX_KEYSTORE_PASSWORD) -and
        -not [string]::IsNullOrWhiteSpace($env:AFFLUX_KEY_ALIAS) -and
        -not [string]::IsNullOrWhiteSpace($env:AFFLUX_KEY_PASSWORD)
    )
    if (-not $hasEnvSigning -and -not (Test-Path $keystorePropsPath)) {
        Write-Error @"
Release signing is not configured.
Provide either:
  1) Environment variables: AFFLUX_KEYSTORE_PATH, AFFLUX_KEYSTORE_PASSWORD, AFFLUX_KEY_ALIAS, AFFLUX_KEY_PASSWORD
  2) Gitignored file: $keystorePropsPath (storeFile, storePassword, keyAlias, keyPassword)

To generate a keystore:
  keytool -genkeypair -v -keystore afflux-release.jks -keyalg RSA -keysize 4096 -validity 10000 -alias afflux

Or pass -AllowUnsigned to build an unsigned release APK.
"@
        exit 1
    }
}

if (-not [string]::IsNullOrWhiteSpace($NdkVersion)) {
    if ([string]::IsNullOrWhiteSpace($env:ANDROID_HOME)) {
        throw "ANDROID_HOME must be set when specifying -NdkVersion"
    }
    $ndkPath = Join-Path $env:ANDROID_HOME "ndk\$NdkVersion"
    if (-not (Test-Path $ndkPath)) {
        throw "Android NDK not found at $ndkPath"
    }
    $env:ANDROID_NDK_HOME = $ndkPath
    $env:ANDROID_NDK_ROOT = $ndkPath
    $env:NDK_HOME = $ndkPath
} else {
    $chosenNdk = @($env:ANDROID_NDK_HOME, $env:ANDROID_NDK_ROOT, $env:NDK_HOME) |
        Where-Object { -not [string]::IsNullOrWhiteSpace($_) -and (Test-Path $_) } |
        Select-Object -First 1
    if ($chosenNdk) {
        $env:ANDROID_NDK_HOME = $chosenNdk
        $env:ANDROID_NDK_ROOT = $chosenNdk
        $env:NDK_HOME = $chosenNdk
    }
}

Push-Location $repoRoot
try {
    if (-not $SkipRust) {
        if ($Lint) {
            $clippyArgs = @()
            foreach ($abi in $Abis) {
                $clippyArgs += "-t"
                $clippyArgs += $abi
            }
            $clippyArgs += @(
                "clippy",
                "-p", "afflux-android-ffi",
                "-p", "afflux-core",
                "-p", "afflux-store",
                "-p", "afflux-domain",
                "-p", "afflux-media",
                "--all-targets",
                "--", "-D", "warnings"
            )
            Write-Host "Running cargo-ndk Clippy for ABIs: $($Abis -join ', ')..."
            & cargo ndk @clippyArgs
            if ($LASTEXITCODE -ne 0) {
                exit $LASTEXITCODE
            }
        }

        if (Test-Path $jniLibsDir) {
            Remove-Item -Recurse -Force $jniLibsDir
        }
        New-Item -ItemType Directory -Force -Path $jniLibsDir | Out-Null

        $ndkArgs = @()
        foreach ($abi in $Abis) {
            $ndkArgs += "-t"
            $ndkArgs += $abi
        }
        $ndkArgs += @("-o", $jniLibsDir, "build", "-p", "afflux-android-ffi")
        if ($Mode -eq "release") {
            $ndkArgs += "--release"
        }

        Write-Host "Building Rust native libraries ($Mode) for ABIs: $($Abis -join ', ')..."
        & cargo ndk @ndkArgs
        if ($LASTEXITCODE -ne 0) {
            exit $LASTEXITCODE
        }

        $primaryAbi = $Abis[0]
        $soPath = Join-Path $jniLibsDir "$primaryAbi\libafflux_android_ffi.so"
        if (-not (Test-Path $soPath)) {
            throw "Expected native library not found at $soPath"
        }

        Write-Host "Generating UniFFI Kotlin bindings..."
        $uniffiArgs = @("generate", $soPath, "--language", "kotlin", "--out-dir", $kotlinOutDir)
        if (-not (Get-Command ktlint -ErrorAction SilentlyContinue)) {
            $uniffiArgs += "--no-format"
        }
        & cargo run -p afflux-android-ffi --bin uniffi-bindgen -- @uniffiArgs
        if ($LASTEXITCODE -ne 0) {
            exit $LASTEXITCODE
        }

        $generatedKt = Join-Path $kotlinOutDir "uniffi\afflux_android_ffi\afflux_android_ffi.kt"
        if (Test-Path $generatedKt) {
            $content = Get-Content $generatedKt -Raw
            $updated = $content.Replace('@file:Suppress("NAME_SHADOWING")', '@file:Suppress("ALL")')
            Set-Content -Path $generatedKt -Value $updated -NoNewline
        }
    }

    $gradleTasks = @()
    if ($Mode -eq "debug") {
        if ($Lint) { $gradleTasks += "lintDebug" }
        $gradleTasks += "assembleDebug"
    } else {
        if ($Lint) { $gradleTasks += "lintRelease" }
        $gradleTasks += "assembleRelease"
    }
    $gradleTasks += "--no-daemon"

    $javaExe = if (-not [string]::IsNullOrWhiteSpace($env:JAVA_HOME)) {
        Join-Path $env:JAVA_HOME "bin\java.exe"
    } else {
        "java"
    }
    $javaVerOut = (& cmd /c "`"$javaExe`" -version 2>&1") | Out-String
    if ($javaVerOut -match 'version "(\d+)') {
        $javaMajor = [int]$Matches[1]
        if ($javaMajor -ge 22 -and ($env:GRADLE_OPTS -notmatch "enable-native-access")) {
            $env:GRADLE_OPTS = ("$($env:GRADLE_OPTS) --enable-native-access=ALL-UNNAMED").Trim()
        }
    }

    Write-Host "Running Gradle tasks: $($gradleTasks -join ' ')..."
    Push-Location $androidDir
    try {
        & .\gradlew.bat @gradleTasks
        if ($LASTEXITCODE -ne 0) {
            exit $LASTEXITCODE
        }
    } finally {
        Pop-Location
    }

    $apkDir = Join-Path $androidDir "app\build\outputs\apk\$Mode"
    if (-not (Test-Path $apkDir)) {
        throw "Expected APK output directory not found: $apkDir"
    }

    Write-Host "`nBuilt APKs ($Mode):"
    $apks = Get-ChildItem -Path $apkDir -Filter "*.apk" | Sort-Object Name
    $apks | Select-Object Name, Length, FullName | Format-Table -AutoSize

    if ($Install) {
        if ([string]::IsNullOrWhiteSpace($env:ANDROID_HOME)) {
            throw "ANDROID_HOME is required for -Install"
        }
        $adb = Join-Path $env:ANDROID_HOME "platform-tools\adb.exe"
        $targetApk = $apks | Where-Object { $_.Name -match "arm64-v8a" } | Select-Object -First 1
        if (-not $targetApk) {
            $targetApk = $apks | Select-Object -First 1
        }
        if (-not $targetApk) {
            throw "No APK found to install in $apkDir"
        }
        Write-Host "Installing $($targetApk.Name) via adb..."
        & $adb install -r $targetApk.FullName
        if ($LASTEXITCODE -ne 0) {
            exit $LASTEXITCODE
        }
    }
} finally {
    Pop-Location
}
