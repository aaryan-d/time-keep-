# autostart.ps1 - start activity-timer-agent at Windows logon via a Startup-folder shortcut.
#
#   Install:  powershell -ExecutionPolicy Bypass -File scripts\autostart.ps1
#   Remove:   powershell -ExecutionPolicy Bypass -File scripts\autostart.ps1 -Remove
#
# Idempotent: re-running install just refreshes the shortcut. The shortcut passes
# an explicit --data-dir so agent.db never depends on the launch CWD, and runs in
# a hidden window (background service). Keep this file pure ASCII so Windows
# PowerShell 5.1 (ANSI reads of BOM-less files) parses it correctly.

param(
    [switch]$Remove,
    [string]$Exe = (Join-Path $PSScriptRoot "..\agent\target\release\activity-timer-agent.exe")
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

$exeFull = [IO.Path]::GetFullPath($Exe)
if (-not (Test-Path $exeFull)) {
    throw "activity-timer-agent.exe not found at '$exeFull' - build it first: cd agent; cargo build --release"
}
$dataDir = [IO.Path]::GetFullPath((Join-Path $PSScriptRoot "..\agent\db"))

$shell = New-Object -ComObject WScript.Shell
$shortcut = $shell.CreateShortcut($link)                    # overwrites if present -> idempotent
$shortcut.TargetPath = $exeFull
$shortcut.Arguments = "--data-dir `"$dataDir`""
$shortcut.WorkingDirectory = [IO.Path]::GetDirectoryName($exeFull)
$shortcut.WindowStyle = 0                                   # hidden window (background service)
$shortcut.Description = "Activity Timer - local activity agent"
$shortcut.Save()

Write-Host "Autostart installed: $link"
Write-Host "  exe:      $exeFull"
Write-Host "  data dir: $dataDir"
Write-Host "Remove with: powershell -ExecutionPolicy Bypass -File scripts\autostart.ps1 -Remove"