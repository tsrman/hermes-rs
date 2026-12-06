<#
.SYNOPSIS
    Register Windows Scheduled Tasks for Hermes Agent (hsr gateway, hsr owner, hsr cron tick).
.DESCRIPTION
    Creates per-user Windows Scheduled Tasks without third-party service wrappers:
      - HermesRs-Gateway : runs `hsr.exe gateway run` at user logon with automatic restart.
      - HermesRs-Owner   : runs `hsr.exe owner` at user logon with automatic restart.
      - HermesRs-Cron    : runs `hsr.exe cron tick` every minute (skips overlap if already running).
.EXAMPLE
    .\install-services.ps1 -BinaryPath C:\Tools\hsr\hsr.exe -Service gateway -StartNow
.EXAMPLE
    .\install-services.ps1 -Service all -Profile work -WorkDir C:\Projects\work
#>
[CmdletBinding()]
param(
    [Parameter()]
    [string]$BinaryPath = '',

    [Parameter()]
    [ValidateSet('gateway', 'owner', 'cron', 'all')]
    [string]$Service = 'gateway',

    [Parameter()]
    [string]$Profile = '',

    [Parameter()]
    [string]$WorkDir = $env:USERPROFILE,

    [Parameter()]
    [switch]$StartNow,

    [Parameter()]
    [switch]$Visible
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

if ([string]::IsNullOrWhiteSpace($BinaryPath)) {
    $cmd = Get-Command 'hsr.exe' -ErrorAction SilentlyContinue
    if ($null -ne $cmd) {
        $BinaryPath = $cmd.Source
    }
}

if ([string]::IsNullOrWhiteSpace($BinaryPath) -or -not (Test-Path -LiteralPath $BinaryPath -PathType Leaf)) {
    throw "Could not find hsr.exe. Pass -BinaryPath C:\path\to\hsr.exe or add hsr.exe to PATH."
}

$BinaryPath = (Resolve-Path -LiteralPath $BinaryPath).Path
if (-not (Test-Path -LiteralPath $WorkDir -PathType Container)) {
    throw "Working directory does not exist: $WorkDir"
}
$WorkDir = (Resolve-Path -LiteralPath $WorkDir).Path

$profilePrefix = ''
$taskSuffix = ''
if (-not [string]::IsNullOrWhiteSpace($Profile)) {
    if ($Profile -notmatch '^[A-Za-z0-9._-]+$') {
        throw "Invalid profile name '$Profile'. Use letters, digits, '.', '_' or '-'."
    }
    $profilePrefix = "-p $Profile "
    $taskSuffix = "-$Profile"
}

$targets = if ($Service -eq 'all') { @('gateway', 'owner', 'cron') } else { @($Service) }
$principal = New-ScheduledTaskPrincipal -UserId ([System.Security.Principal.WindowsIdentity]::GetCurrent().Name) -LogonType Interactive -RunLevel Limited

# Launch console `hsr.exe` headlessly via conhost.exe by default so background tasks and
# 1-minute `cron tick` invocations do not flash or hold open a visible console window.
function New-HsrTaskAction {
    param(
        [string]$HsrArgs
    )
    if ($Visible) {
        return New-ScheduledTaskAction -Execute $BinaryPath -Argument $HsrArgs -WorkingDirectory $WorkDir
    }
    return New-ScheduledTaskAction `
        -Execute 'conhost.exe' `
        -Argument "--headless `"$BinaryPath`" $HsrArgs" `
        -WorkingDirectory $WorkDir
}

foreach ($target in $targets) {
    switch ($target) {
        'gateway' {
            $taskName = "HermesRs-Gateway$taskSuffix"
            $hsrArgs = "${profilePrefix}gateway run"
            $action = New-HsrTaskAction -HsrArgs $hsrArgs
            $trigger = New-ScheduledTaskTrigger -AtLogOn -User $env:USERNAME
            $settings = New-ScheduledTaskSettingsSet `
                -AllowStartIfOnBatteries `
                -DontStopIfGoingOnBatteries `
                -ExecutionTimeLimit ([TimeSpan]::Zero) `
                -RestartCount 3 `
                -RestartInterval (New-TimeSpan -Minutes 1) `
                -MultipleInstances IgnoreNew
            $desc = 'Hermes Agent HTTP/SSE Runs API gateway (hsr gateway run)'
        }
        'owner' {
            $taskName = "HermesRs-Owner$taskSuffix"
            $hsrArgs = "${profilePrefix}owner"
            $action = New-HsrTaskAction -HsrArgs $hsrArgs
            $trigger = New-ScheduledTaskTrigger -AtLogOn -User $env:USERNAME
            $settings = New-ScheduledTaskSettingsSet `
                -AllowStartIfOnBatteries `
                -DontStopIfGoingOnBatteries `
                -ExecutionTimeLimit ([TimeSpan]::Zero) `
                -RestartCount 3 `
                -RestartInterval (New-TimeSpan -Minutes 1) `
                -MultipleInstances IgnoreNew
            $desc = 'Hermes Agent local session owner daemon (hsr owner)'
        }
        'cron' {
            $taskName = "HermesRs-Cron$taskSuffix"
            $hsrArgs = "${profilePrefix}cron tick"
            $action = New-HsrTaskAction -HsrArgs $hsrArgs
            $trigger = New-ScheduledTaskTrigger `
                -Once `
                -At (Get-Date).AddMinutes(1) `
                -RepetitionInterval (New-TimeSpan -Minutes 1) `
                -RepetitionDuration (New-TimeSpan -Days 3650)
            $settings = New-ScheduledTaskSettingsSet `
                -AllowStartIfOnBatteries `
                -DontStopIfGoingOnBatteries `
                -StartWhenAvailable `
                -ExecutionTimeLimit (New-TimeSpan -Minutes 10) `
                -MultipleInstances IgnoreNew
            $desc = 'Hermes Agent scheduled jobs runner (hsr cron tick)'
        }
    }

    Register-ScheduledTask -TaskName $taskName -Action $action -Trigger $trigger -Principal $principal -Settings $settings -Description $desc -Force | Out-Null
    Write-Host "Registered scheduled task '$taskName' -> $BinaryPath $hsrArgs"

    if ($StartNow) {
        Start-ScheduledTask -TaskName $taskName
        Write-Host "Started '$taskName'"
    }
}
