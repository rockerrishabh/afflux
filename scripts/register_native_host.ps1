param(
    [string]$HostExePath = "E:\afflux\target\debug\afflux-native-host.exe"
)

$ErrorActionPreference = "Stop"

$repoRoot = Split-Path -Parent $PSScriptRoot
$outDir = Join-Path $repoRoot "target\native-host"
New-Item -ItemType Directory -Force -Path $outDir | Out-Null

# Derive the exact Chromium extension ID from extension/chromium/manifest.json "key"
$chromiumManifestPath = Join-Path $repoRoot "extension\chromium\manifest.json"
$chromiumManifest = Get-Content $chromiumManifestPath -Raw | ConvertFrom-Json
if (-not $chromiumManifest.key) {
    throw "extension/chromium/manifest.json is missing a 'key' field"
}
$derBytes = [Convert]::FromBase64String($chromiumManifest.key)
$sha = [System.Security.Cryptography.SHA256]::Create()
$hashBytes = $sha.ComputeHash($derBytes)
$chromeIdChars = New-Object System.Text.StringBuilder
for ($i = 0; $i -lt 16; $i++) {
    $b = $hashBytes[$i]
    [void]$chromeIdChars.Append([char](97 + ($b -shr 4)))
    [void]$chromeIdChars.Append([char](97 + ($b -band 0x0F)))
}
$chromeExtensionId = $chromeIdChars.ToString()

$firefoxManifestPath = Join-Path $repoRoot "extension\firefox\manifest.json"
$firefoxManifest = Get-Content $firefoxManifestPath -Raw | ConvertFrom-Json
$firefoxExtensionId = $firefoxManifest.browser_specific_settings.gecko.id

$chromeHostManifestPath = Join-Path $outDir "dev.afflux.host.chromium.json"
$firefoxHostManifestPath = Join-Path $outDir "dev.afflux.host.firefox.json"

$chromeHostObj = [ordered]@{
    name = "dev.afflux.host"
    description = "Afflux native messaging host"
    path = $HostExePath
    type = "stdio"
    allowed_origins = @("chrome-extension://$chromeExtensionId/")
}
$firefoxHostObj = [ordered]@{
    name = "dev.afflux.host"
    description = "Afflux native messaging host"
    path = $HostExePath
    type = "stdio"
    allowed_extensions = @($firefoxExtensionId)
}

$utf8NoBom = New-Object System.Text.UTF8Encoding($false)
[System.IO.File]::WriteAllText($chromeHostManifestPath, ($chromeHostObj | ConvertTo-Json -Depth 4), $utf8NoBom)
[System.IO.File]::WriteAllText($firefoxHostManifestPath, ($firefoxHostObj | ConvertTo-Json -Depth 4), $utf8NoBom)

$chromeRegKey = "HKCU:\Software\Google\Chrome\NativeMessagingHosts\dev.afflux.host"
$firefoxRegKey = "HKCU:\Software\Mozilla\NativeMessagingHosts\dev.afflux.host"

New-Item -Path $chromeRegKey -Force | Out-Null
Set-ItemProperty -Path $chromeRegKey -Name "(Default)" -Value $chromeHostManifestPath

New-Item -Path $firefoxRegKey -Force | Out-Null
Set-ItemProperty -Path $firefoxRegKey -Name "(Default)" -Value $firefoxHostManifestPath

Write-Host "Registered Chrome host manifest: $chromeHostManifestPath (extension ID: $chromeExtensionId)"
Write-Host "Registered Firefox host manifest: $firefoxHostManifestPath (extension ID: $firefoxExtensionId)"
