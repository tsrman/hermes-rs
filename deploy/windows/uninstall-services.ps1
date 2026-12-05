<#
.SYNOPSIS
    Stop and remove Windows Scheduled Tasks registered by install-services.ps1.
.EXAMPLE
    .\uninstall-services.ps1 -Service all
.EXAMPLE
    .\uninstall-services.ps1 -Service gateway -Profile work
#>
[CmdletBinding()]
param(
    [Parameter()]
    [ValidateSet('gateway', 'owner', 'cron', 'all')]
    [string]$Service = 'all',

    [Parameter()]
    [string]$Profile = ''
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$taskSuffix = ''
if (-not [string]::IsNullOrWhiteSpace($Profile)) {
    if ($Profile -notmatch '^[A-Za-z0-9._-]+$') {
        throw "Invalid profile name '$Profile'."
    }
    $taskSuffix = "-$Profile"
}

$targets = if ($Service -eq 'all') { @('gateway', 'owner', 'cron') } else { @($Service) }

foreach ($target in $targets) {
    $namePart = switch ($target) {
        'gateway' { 'Gateway' }
        'owner'   { 'Owner' }
        'cron'    { 'Cron' }
    }
    $taskName = "HermesRs-$namePart$taskSuffix"
    $existing = Get-ScheduledTask -TaskName $taskName -ErrorAction SilentlyContinue
    if ($null -eq $existing) {
        Write-Host "Task '$taskName' is not registered (skipping)."
        continue
    }
    Stop-ScheduledTask -TaskName $taskName -ErrorAction SilentlyContinue
    Unregister-ScheduledTask -TaskName $taskName -Confirm:$false
    Write-Host "Removed scheduled task '$taskName'"
}
