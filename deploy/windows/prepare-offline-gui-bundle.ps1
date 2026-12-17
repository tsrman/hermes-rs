<#
.SYNOPSIS
    Repack a Windows Hermes GUI release archive with corporate/custom skills for air-gapped rollout.
.DESCRIPTION
    Runs completely offline. Takes an official `hsr-gui-<version>-x86_64-pc-windows-msvc.zip`
    archive and injects corporate skills either on top of official `bundled-skills.zip` or
    replacing official skills completely (`-ReplaceOfficialSkills`).
.EXAMPLE
    .\prepare-offline-gui-bundle.ps1 `
        -ReleaseZip .\hsr-gui-0.7.43-x86_64-pc-windows-msvc.zip `
        -CustomSkillsPath C:\Corp\hermes-skills `
        -OutputZip .\hsr-gui-corp-offline.zip
.EXAMPLE
    .\prepare-offline-gui-bundle.ps1 `
        -ReleaseZip .\hsr-gui-0.7.43-x86_64-pc-windows-msvc.zip `
        -CustomSkillsPath C:\Corp\hermes-skills.zip `
        -ReplaceOfficialSkills `
        -OutputZip .\hsr-gui-corp-only.zip
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)]
    [string]$ReleaseZip,

    [Parameter()]
    [string]$CustomSkillsPath = '',

    [Parameter()]
    [string]$OfficialSkillsZip = '',

    [Parameter()]
    [switch]$ReplaceOfficialSkills,

    [Parameter(Mandatory = $true)]
    [string]$OutputZip
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

if (-not (Test-Path -LiteralPath $ReleaseZip -PathType Leaf)) {
    throw "Release archive not found: $ReleaseZip"
}
if (-not [string]::IsNullOrWhiteSpace($CustomSkillsPath) -and -not (Test-Path -LiteralPath $CustomSkillsPath)) {
    throw "Custom skills path not found: $CustomSkillsPath"
}
if (-not [string]::IsNullOrWhiteSpace($OfficialSkillsZip) -and -not (Test-Path -LiteralPath $OfficialSkillsZip -PathType Leaf)) {
    throw "Official skills archive not found: $OfficialSkillsZip"
}
if ($ReplaceOfficialSkills -and [string]::IsNullOrWhiteSpace($CustomSkillsPath)) {
    throw "-ReplaceOfficialSkills requires -CustomSkillsPath."
}

$tmpRoot = Join-Path ([System.IO.Path]::GetTempPath()) ("hsr-gui-bundle-" + [System.Guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Force -Path $tmpRoot | Out-Null

try {
    Expand-Archive -LiteralPath $ReleaseZip -DestinationPath $tmpRoot -Force

    if ($ReplaceOfficialSkills) {
        foreach ($stale in @('bundled-skills.zip', 'skills')) {
            $p = Join-Path $tmpRoot $stale
            if (Test-Path -LiteralPath $p) {
                Remove-Item -LiteralPath $p -Recurse -Force
            }
        }
    } elseif (-not [string]::IsNullOrWhiteSpace($OfficialSkillsZip)) {
        Copy-Item -LiteralPath $OfficialSkillsZip -Destination (Join-Path $tmpRoot 'bundled-skills.zip') -Force
    }

    if (-not [string]::IsNullOrWhiteSpace($CustomSkillsPath)) {
        foreach ($stale in @('custom-skills', 'custom-skills.zip')) {
            $p = Join-Path $tmpRoot $stale
            if (Test-Path -LiteralPath $p) {
                Remove-Item -LiteralPath $p -Recurse -Force
            }
        }
        if (Test-Path -LiteralPath $CustomSkillsPath -PathType Container) {
            Copy-Item -LiteralPath $CustomSkillsPath -Destination (Join-Path $tmpRoot 'custom-skills') -Recurse -Force
        } else {
            Copy-Item -LiteralPath $CustomSkillsPath -Destination (Join-Path $tmpRoot 'custom-skills.zip') -Force
        }
    }

    $outParent = Split-Path -Parent $OutputZip
    if (-not [string]::IsNullOrWhiteSpace($outParent)) {
        New-Item -ItemType Directory -Force -Path $outParent | Out-Null
    }
    if (Test-Path -LiteralPath $OutputZip) {
        Remove-Item -LiteralPath $OutputZip -Force
    }

    $items = Get-ChildItem -LiteralPath $tmpRoot
    Compress-Archive -Path ($items | ForEach-Object { $_.FullName }) -DestinationPath $OutputZip -Force
    $hash = (Get-FileHash -LiteralPath $OutputZip -Algorithm SHA256).Hash.ToLower()
    Write-Host "Created offline bundle: $OutputZip" -ForegroundColor Green
    Write-Host "SHA256: $hash"
} finally {
    if (Test-Path -LiteralPath $tmpRoot) {
        Remove-Item -LiteralPath $tmpRoot -Recurse -Force
    }
}
