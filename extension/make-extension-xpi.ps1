# Build permanent-install artifacts for the Activity Timer extensions.
#   extension/firefox.xpi  — permanent add-on for Librewolf / Zen (Firefox/Gecko)
#   extension/chrome.zip   — folder zip for Opera (load unpacked from the folder)
#
# Permanent install (Librewolf/Zen):
#   1. about:config  ->  set  xpinstall.signatures.required = false   (local unsigned install)
#   2. about:addons  ->  "Install Add-on From File..."  ->  select extension/firefox.xpi
#   (or submit the xpi to AMO as unlisted for a signed permanent install)
# Opera: opera://extensions -> Developer mode -> Load unpacked -> extension/chrome/ (persists across restarts).

$ErrorActionPreference = "Stop"
$ext = $PSScriptRoot
& (Join-Path $ext "build-extension.ps1")

$ff = Join-Path $ext "firefox"
$ch = Join-Path $ext "chrome"

$xpi = Join-Path $ext "firefox.xpi"
if (Test-Path $xpi) { Remove-Item $xpi -Force }
# Compress-Archive only emits .zip; build to a temp zip then rename to .xpi.
$tmpZip = Join-Path $ext "firefox_build.zip"
if (Test-Path $tmpZip) { Remove-Item $tmpZip -Force }
Compress-Archive -Path (Join-Path $ff "*") -DestinationPath $tmpZip -Force
Move-Item $tmpZip $xpi -Force

$zip = Join-Path $ext "chrome.zip"
if (Test-Path $zip) { Remove-Item $zip -Force }
Compress-Archive -Path (Join-Path $ch "*") -DestinationPath $zip -Force

Write-Host "Built:"
Write-Host "  $xpi  (Librewolf/Zen permanent install)"
Write-Host "  $zip  (Opera folder zip)"