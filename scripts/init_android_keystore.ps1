param(
    [string]$KeystorePath = "apps\android\afflux-release.jks",
    [string]$Alias = "afflux",
    [string]$DistinguishedName = "CN=Afflux, O=Afflux, L=Local, C=US",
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

if ($Force) {
    if (Test-Path $resolvedKeystore) { Remove-Item -Force $resolvedKeystore }
    if (Test-Path $propsPath) { Remove-Item -Force $propsPath }
}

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

& $keytool -genkeypair -v `
    -storetype PKCS12 `
    -keystore $resolvedKeystore `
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
