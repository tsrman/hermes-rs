<#
.SYNOPSIS
    Uninstall Hermes GUI (hsr-gui.exe) and its Start Menu / Desktop shortcuts on Windows.
.DESCRIPTION
    Removes the installed binaries and shortcuts without deleting user profile data (~/.hsr)
    unless -RemoveProfile is explicitly passed.
.EXAMPLE
    .\uninstall-gui.ps1
#>
[CmdletBinding()]
param(
    [Parameter()]
    [string]$InstallDir = (Join-Path $env:LOCALAPPDATA 'hermes-rs'),

    [Parameter()]
    [switch]$RemoveProfile
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$shortcuts = @(
    (Join-Path $env:APPDATA 'Microsoft\Windows\Start Menu\Programs\Hermes GUI.lnk')
)
$desktopDir = [Environment]::GetFolderPath('Desktop')
if (-not [string]::IsNullOrWhiteSpace($desktopDir)) {
    $shortcuts += (Join-Path $desktopDir 'Hermes GUI.lnk')
}

foreach ($lnk in $shortcuts) {
    if (Test-Path -LiteralPath $lnk -PathType Leaf) {
        Remove-Item -LiteralPath $lnk -Force
        Write-Host "Removed shortcut: $lnk"
    }
}

if (Test-Path -LiteralPath $InstallDir) {
    $running = Get-Process -Name 'hsr-gui' -ErrorAction SilentlyContinue
    if ($null -ne $running) {
        Write-Warning "hsr-gui.exe is currently running. Close Hermes GUI and re-run uninstall-gui.ps1 to remove $InstallDir."
    } else {
        Remove-Item -LiteralPath $InstallDir -Recurse -Force
        Write-Host "Removed install directory: $InstallDir"
    }
}

if ($RemoveProfile) {
    $profileDir = if (-not [string]::IsNullOrWhiteSpace($env:HSR_HOME)) {
        $env:HSR_HOME
    } elseif (-not [string]::IsNullOrWhiteSpace($env:HERMES_HOME)) {
        $env:HERMES_HOME
    } else {
        Join-Path $env:USERPROFILE '.hsr'
    }
    if (Test-Path -LiteralPath $profileDir) {
        Remove-Item -LiteralPath $profileDir -Recurse -Force
        Write-Host "Removed profile directory: $profileDir"
    }
} else {
    Write-Host "User profile (~/.hsr) was preserved."
}
