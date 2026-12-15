# autostart.ps1 - start activity-timer-agent at Windows logon via a Startup-folder shortcut.
#
#   Install:  powershell -ExecutionPolicy Bypass -File scripts\autostart.ps1
#   Remove:   powershell -ExecutionPolicy Bypass -File scripts\autostart.ps1 -Remove
#   Custom:   powershell -ExecutionPolicy Bypass -File scripts\autostart.ps1 -Exe "C:\path\activity-timer-agent.exe"
#
# Exe resolution (first match wins):
#   1. -Exe parameter, if given
#   2. %LOCALAPPDATA%\ActivityTimer\activity-timer-agent.exe  (recommended stable
#      location for the downloaded exe - plan.md §17.5)
#   3. repo build: ..\agent\target\release\activity-timer-agent.exe
#
# No --data-dir is passed: agent.toml + db/ live NEXT TO THE EXE, so replacing
# the exe in the same folder preserves setup across upgrades (§17.5). The
# shortcut's working directory is the exe dir, keeping config discovery stable.
# Idempotent: re-running install just refreshes the shortcut. Hidden window
# (background service). Keep this file pure ASCII for Windows PowerShell 5.1.

param(
    [switch]$Remove,
    [string]$Exe = "",
    [string]$DataDir = ""
)

$ErrorActionPreference = "Stop"
$startup = [Environment]::GetFolderPath("Startup")          # == shell:startup
$link = Join-Path $startup "Activity Timer Agent.lnk"
$legacyLink = Join-Path $startup "Time Tracker.lnk"         # v1 shortcut, cleaned up on -Remove

if ($Remove) {
    if (Test-Path $link) { Remove-Item $link -Force; Write-Host "Removed autostart shortcut: $link" }
    else { Write-Host "No autostart shortcut found - nothing to remove." }
    if (Test-Path $legacyLink) { Remove-Item $legacyLink -Force; Write-Host "Removed legacy v1 shortcut: $legacyLink" }
    return
}

# Resolve the exe: -Exe → %LOCALAPPDATA%\ActivityTimer → repo build path.
$candidates = @()
if ($Exe) { $candidates += $Exe }
$candidates += (Join-Path $env:LOCALAPPDATA "ActivityTimer\activity-timer-agent.exe")
$candidates += (Join-Path $PSScriptRoot "..\agent\target\release\activity-timer-agent.exe")

$exeFull = $null
foreach ($c in $candidates) {
    if (Test-Path $c) { $exeFull = [IO.Path]::GetFullPath($c); break }
}
if (-not $exeFull) {
    Write-Host "activity-timer-agent.exe not found. Looked at:"
    foreach ($c in $candidates) { Write-Host "  $c" }
    throw "Download the exe (Releases page) into %LOCALAPPDATA%\ActivityTimer\, or build it: cd agent; cargo build --release"
}

$shell = New-Object -ComObject WScript.Shell
$shortcut = $shell.CreateShortcut($link)                    # overwrites if present -> idempotent
$shortcut.TargetPath = $exeFull
if ($DataDir) {
    # Optional override (dev builds): keep agent.db at a fixed location.
    $shortcut.Arguments = "--data-dir `"$([IO.Path]::GetFullPath($DataDir))`""
}
$shortcut.WorkingDirectory = [IO.Path]::GetDirectoryName($exeFull)
$shortcut.WindowStyle = 0                                   # hidden window (background service)
$shortcut.Description = "Activity Timer - local activity agent"
$shortcut.Save()

Write-Host "Autostart installed: $link"
Write-Host "  exe: $exeFull"
Write-Host "  config + db live next to the exe (upgrades preserve setup)"
Write-Host "Remove with: powershell -ExecutionPolicy Bypass -File scripts\autostart.ps1 -Remove"