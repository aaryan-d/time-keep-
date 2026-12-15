# Builds two distributable extension folders from the shared codebase:
#   extension/firefox/  -> manifest.firefox.json as manifest.json + shared files (Librewolf)
#   extension/chrome/   -> manifest.chrome.json  as manifest.json + shared files (Opera)
# Run:  powershell -ExecutionPolicy Bypass -File build-extension.ps1
$ErrorActionPreference = "Stop"

$root = $PSScriptRoot
$sharedFiles = @("background.js", "yt-channel.js", "popup.html", "popup.css", "popup.js")

$targets = @(
    @{ Dir = "firefox"; Manifest = "manifest.firefox.json" },
    @{ Dir = "chrome";  Manifest = "manifest.chrome.json" }
)

foreach ($f in $sharedFiles) {
    if (-not (Test-Path (Join-Path $root $f))) { throw "Missing shared file: $f" }
}

foreach ($t in $targets) {
    $manifestPath = Join-Path $root $t.Manifest
    if (-not (Test-Path $manifestPath)) { throw "Missing manifest: $($t.Manifest)" }
    # Fail fast on invalid JSON before copying anything.
    Get-Content $manifestPath -Raw | ConvertFrom-Json | Out-Null

    $dest = Join-Path $root $t.Dir
    if (Test-Path $dest) { Remove-Item $dest -Recurse -Force }
    New-Item -ItemType Directory -Path $dest | Out-Null

    foreach ($f in $sharedFiles) {
        Copy-Item (Join-Path $root $f) (Join-Path $dest $f)
    }
    Copy-Item $manifestPath (Join-Path $dest "manifest.json")
    Write-Host "Built $dest"
}

Write-Host "Done. Load extension/firefox in Librewolf and Zen, extension/chrome in Opera (see README.md)."