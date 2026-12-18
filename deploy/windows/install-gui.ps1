<#
.SYNOPSIS
    Offline installer for Hermes GUI (hsr-gui.exe) and bundled/corporate skills on Windows.
.DESCRIPTION
    Installs hsr-gui.exe and offline skills packages without any internet access:
      1. Copies hsr-gui.exe, LICENSE, and uninstall-gui.ps1 to -InstallDir.
      2. Stages bundled-skills.zip (unless -SkipOfficialSkills) and optional custom-skills
         (from -CustomSkillsPath or a custom-skills folder/zip next to this script).
      3. Runs `hsr-gui.exe skills sync --offline` to seed <profile>\skills\ cleanly.
      4. Creates a Start Menu shortcut (and optionally a Desktop shortcut).
.EXAMPLE
    .\install-gui.ps1
.EXAMPLE
    .\install-gui.ps1 -CustomSkillsPath C:\Corp\hermes-skills -DesktopShortcut
.EXAMPLE
    .\install-gui.ps1 -SkipOfficialSkills -CustomSkillsPath C:\Corp\hermes-skills.zip
#>
[CmdletBinding()]
param(
    [Parameter()]
    [string]$InstallDir = (Join-Path $env:LOCALAPPDATA 'hermes-rs'),

    [Parameter()]
    [string]$Profile = '',

    [Parameter()]
    [string]$SkillsZip = '',

    [Parameter()]
    [string]$CustomSkillsPath = '',

    [Parameter()]
    [switch]$SkipOfficialSkills,

    [Parameter()]
    [switch]$SkipSkills,

    [Parameter()]
    [switch]$ForceSkills,

    [Parameter()]
    [switch]$NoShortcuts,

    [Parameter()]
    [switch]$DesktopShortcut,

    [Parameter()]
    [switch]$Launch
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$scriptDir = Split-Path -Parent $MyInvocation.MyCommand.Path
$sourceExe = Join-Path $scriptDir 'hsr-gui.exe'
if (-not (Test-Path -LiteralPath $sourceExe -PathType Leaf)) {
    throw "hsr-gui.exe not found next to install-gui.ps1 ($scriptDir)."
}

if (-not [string]::IsNullOrWhiteSpace($Profile) -and $Profile -notmatch '^[A-Za-z0-9._-]+$') {
    throw "Invalid profile name '$Profile'. Use letters, digits, '.', '_' or '-'."
}

function Copy-ItemClean {
    param(
        [string]$Source,
        [string]$Destination
    )
    $srcResolved = (Resolve-Path -LiteralPath $Source).Path
    if (Test-Path -LiteralPath $Destination) {
        $dstResolved = (Resolve-Path -LiteralPath $Destination).Path
        if ($srcResolved.Equals($dstResolved, [System.StringComparison]::OrdinalIgnoreCase)) {
            return
        }
        Remove-Item -LiteralPath $Destination -Recurse -Force
    }
    Copy-Item -LiteralPath $Source -Destination $Destination -Recurse -Force
}

New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null
$InstallDir = (Resolve-Path -LiteralPath $InstallDir).Path

$destExe = Join-Path $InstallDir 'hsr-gui.exe'
Copy-ItemClean -Source $sourceExe -Destination $destExe

foreach ($extraFile in @('LICENSE', 'uninstall-gui.ps1', 'README-OFFLINE.txt')) {
    $src = Join-Path $scriptDir $extraFile
    if (Test-Path -LiteralPath $src -PathType Leaf) {
        Copy-ItemClean -Source $src -Destination (Join-Path $InstallDir $extraFile)
    }
}

$destBundledZip = Join-Path $InstallDir 'bundled-skills.zip'
$destBundledDir = Join-Path $InstallDir 'skills'
$destCustomDir = Join-Path $InstallDir 'custom-skills'
$destCustomZip = Join-Path $InstallDir 'custom-skills.zip'

$hasOfficialSource = $false
if ($SkipOfficialSkills) {
    foreach ($stale in @($destBundledZip, $destBundledDir)) {
        if (Test-Path -LiteralPath $stale) {
            Remove-Item -LiteralPath $stale -Recurse -Force
        }
    }
} else {
    $officialZip = if (-not [string]::IsNullOrWhiteSpace($SkillsZip)) {
        if (-not (Test-Path -LiteralPath $SkillsZip -PathType Leaf)) {
            throw "Official skills archive not found: $SkillsZip"
        }
        $SkillsZip
    } else {
        Join-Path $scriptDir 'bundled-skills.zip'
    }

    if (Test-Path -LiteralPath $officialZip -PathType Leaf) {
        Copy-ItemClean -Source $officialZip -Destination $destBundledZip
        $hasOfficialSource = $true
    } elseif (Test-Path -LiteralPath (Join-Path $scriptDir 'skills') -PathType Container) {
        Copy-ItemClean -Source (Join-Path $scriptDir 'skills') -Destination $destBundledDir
        $hasOfficialSource = $true
    }
}

$hasCustomSource = $false
$resolvedCustom = ''
if (-not [string]::IsNullOrWhiteSpace($CustomSkillsPath)) {
    if (-not (Test-Path -LiteralPath $CustomSkillsPath)) {
        throw "Custom skills path not found: $CustomSkillsPath"
    }
    $resolvedCustom = $CustomSkillsPath
} elseif (Test-Path -LiteralPath (Join-Path $scriptDir 'custom-skills') -PathType Container) {
    $resolvedCustom = Join-Path $scriptDir 'custom-skills'
} elseif (Test-Path -LiteralPath (Join-Path $scriptDir 'custom-skills.zip') -PathType Leaf) {
    $resolvedCustom = Join-Path $scriptDir 'custom-skills.zip'
}

if (-not [string]::IsNullOrWhiteSpace($resolvedCustom)) {
    if (Test-Path -LiteralPath $resolvedCustom -PathType Container) {
        if (Test-Path -LiteralPath $destCustomZip) {
            Remove-Item -LiteralPath $destCustomZip -Force
        }
        Copy-ItemClean -Source $resolvedCustom -Destination $destCustomDir
        $hasCustomSource = $true
    } elseif (Test-Path -LiteralPath $resolvedCustom -PathType Leaf) {
        if (Test-Path -LiteralPath $destCustomDir) {
            Remove-Item -LiteralPath $destCustomDir -Recurse -Force
        }
        Copy-ItemClean -Source $resolvedCustom -Destination $destCustomZip
        $hasCustomSource = $true
    }
}

Write-Host "Installed hsr-gui.exe -> $destExe" -ForegroundColor Green

if (-not $SkipSkills) {
    if ($hasOfficialSource -or $hasCustomSource) {
        $syncArgs = @()
        if (-not [string]::IsNullOrWhiteSpace($Profile)) {
            $syncArgs += @('-p', $Profile)
        }
        $syncArgs += @('skills', 'sync', '--offline')
        if ($ForceSkills) {
            $syncArgs += '--force'
        }
        Write-Host "Syncing skills offline..." -ForegroundColor Cyan
        # hsr-gui.exe uses the Windows GUI subsystem (no console window), so Start-Process -Wait
        # ensures PowerShell waits synchronously and returns the real exit code.
        $syncProc = Start-Process -FilePath $destExe -ArgumentList $syncArgs -Wait -NoNewWindow -PassThru
        if ($syncProc.ExitCode -ne 0) {
            throw "Offline skills sync failed with exit code $($syncProc.ExitCode)."
        }
    } else {
        Write-Warning "No bundled or custom skills found next to install-gui.ps1; skipped skills sync."
    }
}

function New-HermesShortcut {
    param(
        [string]$ShortcutPath,
        [string]$TargetPath,
        [string]$WorkingDirectory
    )
    $parent = Split-Path -Parent $ShortcutPath
    New-Item -ItemType Directory -Force -Path $parent | Out-Null
    $shell = New-Object -ComObject WScript.Shell
    $shortcut = $shell.CreateShortcut($ShortcutPath)
    $shortcut.TargetPath = $TargetPath
    $shortcut.WorkingDirectory = $WorkingDirectory
    $shortcut.Description = 'Hermes Agent Desktop GUI'
    $shortcut.Save()
}

if (-not $NoShortcuts) {
    $defaultWorkDir = Join-Path $env:USERPROFILE 'HermesWorkspace'
    New-Item -ItemType Directory -Force -Path $defaultWorkDir | Out-Null

    $startMenuDir = Join-Path $env:APPDATA 'Microsoft\Windows\Start Menu\Programs'
    $startShortcut = Join-Path $startMenuDir 'Hermes GUI.lnk'
    New-HermesShortcut -ShortcutPath $startShortcut -TargetPath $destExe -WorkingDirectory $defaultWorkDir
    Write-Host "Created Start Menu shortcut -> $startShortcut (workspace: $defaultWorkDir)"

    if ($DesktopShortcut) {
        $desktopDir = [Environment]::GetFolderPath('Desktop')
        if (-not [string]::IsNullOrWhiteSpace($desktopDir)) {
            $deskShortcut = Join-Path $desktopDir 'Hermes GUI.lnk'
            New-HermesShortcut -ShortcutPath $deskShortcut -TargetPath $destExe -WorkingDirectory $defaultWorkDir
            Write-Host "Created Desktop shortcut -> $deskShortcut"
        }
    }
}

Write-Host ""
Write-Host "Hermes GUI offline installation complete." -ForegroundColor Green
Write-Host "Launch from Start Menu ('Hermes GUI') or run: `"$destExe`""

if ($Launch) {
    Start-Process -FilePath $destExe
}
