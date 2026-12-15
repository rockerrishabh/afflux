param(
    [string]$KeystorePath = "apps\android\afflux-release.jks",
    [string]$Alias = "afflux",
    [string]$DistinguishedName = "CN=Afflux, O=Afflux Project, C=IN",
    [int]$ValidityDays = 10000,
    [switch]$Force
)

$ErrorActionPreference = "Stop"

$repoRoot = Split-Path -Parent $PSScriptRoot
$resolvedKeystore = if ([System.IO.Path]::IsPathRooted($KeystorePath)) {
    $KeystorePath
} else {
    Join-Path $repoRoot $KeystorePath
}
$propsPath = Join-Path $repoRoot "apps\android\keystore.properties"

if ((Test-Path $resolvedKeystore) -and -not $Force) {
    throw "Keystore already exists at $resolvedKeystore (pass -Force to overwrite)"
}
if ((Test-Path $propsPath) -and -not $Force) {
    throw "keystore.properties already exists at $propsPath (pass -Force to overwrite)"
}

# Generate + verify into a temp keystore first; existing files are only
# replaced after the new keystore passes verification (never delete-then-fail).
$tempKeystore = "$resolvedKeystore.new"

$rng = [System.Security.Cryptography.RandomNumberGenerator]::Create()
$bytes = New-Object byte[] 24
$rng.GetBytes($bytes)
$password = [Convert]::ToBase64String($bytes).Replace("+", "A").Replace("/", "B").Replace("=", "")

$keytool = (Get-Command keytool -ErrorAction SilentlyContinue | Select-Object -First 1 -ExpandProperty Source)
if (-not $keytool -and -not [string]::IsNullOrWhiteSpace($env:JAVA_HOME)) {
    $candidate = Join-Path $env:JAVA_HOME "bin\keytool.exe"
    if (Test-Path $candidate) { $keytool = $candidate }
}
if (-not $keytool) {
    throw "keytool not found on PATH or in JAVA_HOME"
}

if (Test-Path $tempKeystore) { Remove-Item -Force $tempKeystore }
& $keytool -genkeypair -v `
    -storetype PKCS12 `
    -keystore $tempKeystore `
    -alias $Alias `
    -keyalg RSA `
    -keysize 4096 `
    -sigalg SHA256withRSA `
    -validity $ValidityDays `
    -dname $DistinguishedName `
    -storepass $password `
    -keypass $password
if ($LASTEXITCODE -ne 0) {
    exit $LASTEXITCODE
}

# Verify the temp keystore opens with the generated password before replacing anything.
& $keytool -list -keystore $tempKeystore -alias $Alias -storepass $password | Out-Null
if ($LASTEXITCODE -ne 0) {
    Remove-Item -Force $tempKeystore -ErrorAction SilentlyContinue
    throw "Generated keystore failed verification; existing keystore left untouched."
}

# Verified: now replace targets, keeping a .bak of any previous keystore.
if (Test-Path $resolvedKeystore) {
    Move-Item -Force $resolvedKeystore "$resolvedKeystore.bak"
}
Move-Item -Force $tempKeystore $resolvedKeystore
if (Test-Path $propsPath) {
    Move-Item -Force $propsPath "$propsPath.bak"
}

$androidDir = Join-Path $repoRoot "apps\android"
$storeFileValue = if ($resolvedKeystore.StartsWith($androidDir, [System.StringComparison]::OrdinalIgnoreCase)) {
    $resolvedKeystore.Substring($androidDir.Length).TrimStart('\', '/').Replace('\', '/')
} else {
    $resolvedKeystore.Replace('\', '/')
}

$propsContent = @"
storeFile=$storeFileValue
storePassword=$password
keyAlias=$Alias
keyPassword=$password
"@
$utf8NoBom = New-Object System.Text.UTF8Encoding($false)
[System.IO.File]::WriteAllText($propsPath, $propsContent, $utf8NoBom)

Write-Host "`nGenerated self-signed keystore: $resolvedKeystore"
Write-Host "Wrote gitignored signing config: $propsPath"
Write-Host "Back up both files offline before distributing APKs."
Write-Host "`nCertificate fingerprints:"
& $keytool -list -v -keystore $resolvedKeystore -alias $Alias -storepass $password |
    Select-String -Pattern "SHA256:|SHA1:|Owner:|Valid from:"
