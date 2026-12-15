param(
    [int]$MaxLines = 1000
)

$ErrorActionPreference = "Stop"

$violations = @()
$srcFiles = Get-ChildItem -Path "crates" -Recurse -Include "*.rs" -ErrorAction SilentlyContinue |
    Where-Object {
        $_.FullName -notmatch "\\target\\" -and
        $_.FullName -notmatch "\\tests\\" -and
        $_.Name -notmatch "_test\.rs$"
    }

foreach ($file in $srcFiles) {
    $count = (Get-Content $file.FullName).Count
    if ($count -gt $MaxLines) {
        $violations += "$($file.FullName): $count lines (limit $MaxLines)"
    }
}

if ($violations.Count -gt 0) {
    Write-Error ("Production file line-count ratchet exceeded:`n" + ($violations -join "`n"))
    exit 1
}

# Dependency boundary checks via cargo metadata
if (Test-Path "Cargo.toml") {
    $metaJson = cargo metadata --no-deps --format-version 1
    if ($LASTEXITCODE -ne 0) {
        Write-Error "cargo metadata failed"
        exit 1
    }
    $meta = $metaJson | ConvertFrom-Json
    $forbiddenDomainDeps = @("tokio", "rusqlite", "tauri", "uniffi", "reqwest")
    $forbiddenServiceDeps = @("tauri", "uniffi", "jni")

    foreach ($pkg in $meta.packages) {
        if ($pkg.name -eq "afflux-domain") {
            foreach ($dep in $pkg.dependencies) {
                if ($forbiddenDomainDeps -contains $dep.name) {
                    Write-Error "Boundary violation: afflux-domain must not depend on $($dep.name)"
                    exit 1
                }
            }
        }
        if ($pkg.name -eq "afflux-service") {
            foreach ($dep in $pkg.dependencies) {
                if ($forbiddenServiceDeps -contains $dep.name) {
                    Write-Error "Boundary violation: afflux-service must not depend on $($dep.name)"
                    exit 1
                }
            }
        }
    }
}

Write-Host "Guardrails passed."
