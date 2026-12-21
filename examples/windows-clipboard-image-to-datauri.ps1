<#
.SYNOPSIS
    Convert an image from the Windows clipboard into a `data:image/...;base64,...` URI
    for pasting screenshots into `hsr` running over SSH (e.g. inside Windows Terminal).

.DESCRIPTION
    Windows Terminal only pastes plain text into SSH/PTY sessions (`Ctrl+V` ignores raw
    clipboard images). This helper reads the current clipboard image, optionally downscales
    it to `-MaxWidth` pixels, encodes it as PNG or JPEG, and places the resulting
    `data:image/<format>;base64,...` URI back onto the clipboard (or writes it to stdout
    with `-Stdout`). When pasted into `hsr` (TUI, inline REPL, or `hsr chat --oneshot -q`),
    the URI is automatically decoded, saved under `<profile>/cache/scratch/`, and attached
    to the prompt without polluting input history.

    Compatible with Windows PowerShell 5.1 (`powershell.exe`) and PowerShell 7+ (`pwsh.exe -STA`).

.PARAMETER Format
    Output image format: `png` (default, lossless, great for text/UI) or `jpeg` (smaller for large
    photos or full-screen captures over slow SSH links).

.PARAMETER Quality
    JPEG encoding quality (1-100, default: 85). Ignored when `-Format png`.

.PARAMETER MaxWidth
    Maximum output width in pixels while preserving aspect ratio (default: 1920). Set `0` to
    disable resizing.

.PARAMETER Stdout
    Write the data URI to stdout instead of replacing the clipboard contents.

.PARAMETER InstallShortcut
    Create a Windows `.lnk` shortcut (on the Desktop by default) that runs this script via
    `conhost.exe --headless` with the specified `-Hotkey` (`Ctrl+Alt+V` by default).

.PARAMETER Hotkey
    Shortcut hotkey used with `-InstallShortcut` (default: `Ctrl+Alt+V`).

.PARAMETER ShortcutPath
    Optional custom `.lnk` destination path for `-InstallShortcut`. Defaults to
    `<Desktop>\hsr Clipboard Image to DataURI.lnk`.

.EXAMPLE
    # Default lossless PNG (resizes screenshots wider than 1920px), then press Ctrl+V in SSH:
    powershell.exe -NoProfile -ExecutionPolicy Bypass -File .\windows-clipboard-image-to-datauri.ps1

.EXAMPLE
    # Install a Desktop shortcut bound to Ctrl+Alt+V (recommended — avoids Defender/MotW prompts):
    powershell.exe -NoProfile -ExecutionPolicy Bypass -File .\windows-clipboard-image-to-datauri.ps1 -InstallShortcut

.EXAMPLE
    # Compact JPEG for large 4K screenshots:
    pwsh.exe -STA -NoProfile -File .\windows-clipboard-image-to-datauri.ps1 -Format jpeg -Quality 80 -MaxWidth 1600

.EXAMPLE
    # AutoHotkey v2 hotkey (Ctrl+Alt+V converts clipboard image and pastes into Windows Terminal):
    #   #Requires AutoHotkey v2.0
    #   #HotIf WinActive("ahk_exe WindowsTerminal.exe")
    #   ^!v:: {
    #       RunWait('powershell.exe -NoProfile -WindowStyle Hidden -ExecutionPolicy Bypass -File "C:\path\to\windows-clipboard-image-to-datauri.ps1"', , "Hide")
    #       Send("^v")
    #   }
    #   #HotIf
#>

[CmdletBinding()]
param(
    [ValidateSet('png', 'jpeg')]
    [string]$Format = 'png',

    [ValidateRange(1, 100)]
    [int]$Quality = 85,

    [ValidateRange(0, 16384)]
    [int]$MaxWidth = 1920,

    [switch]$Stdout,

    [switch]$InstallShortcut,

    [string]$Hotkey = 'Ctrl+Alt+V',

    [string]$ShortcutPath = ''
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

if ($InstallShortcut) {
    $scriptPath = $PSCommandPath
    if ([string]::IsNullOrWhiteSpace($scriptPath)) {
        throw 'Cannot determine script path; save the script to a file before using -InstallShortcut.'
    }

    if ([string]::IsNullOrWhiteSpace($ShortcutPath)) {
        $desktop = [Environment]::GetFolderPath('Desktop')
        $ShortcutPath = Join-Path $desktop 'hsr Clipboard Image to DataURI.lnk'
    }

    $parentDir = Split-Path -Parent $ShortcutPath
    if (-not [string]::IsNullOrWhiteSpace($parentDir) -and -not (Test-Path -LiteralPath $parentDir)) {
        New-Item -ItemType Directory -Path $parentDir -Force | Out-Null
    }

    $psArgs = @('-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', "`"$scriptPath`"")
    if ($Format -ne 'png') {
        $psArgs += @('-Format', $Format)
    }
    if ($Quality -ne 85) {
        $psArgs += @('-Quality', "$Quality")
    }
    if ($MaxWidth -ne 1920) {
        $psArgs += @('-MaxWidth', "$MaxWidth")
    }

    $conhost = Join-Path $env:SystemRoot 'System32\conhost.exe'
    $psExe = Join-Path $env:SystemRoot 'System32\WindowsPowerShell\v1.0\powershell.exe'

    $ws = New-Object -ComObject WScript.Shell
    $lnk = $ws.CreateShortcut($ShortcutPath)
    $lnk.TargetPath = $conhost
    $lnk.Arguments = '--headless powershell.exe ' + ($psArgs -join ' ')
    $lnk.WorkingDirectory = Split-Path -Parent $scriptPath
    $lnk.Description = 'Convert Windows clipboard image to data:image/...;base64,... for hsr over SSH'
    $lnk.WindowStyle = 7
    $lnk.IconLocation = "$psExe,0"
    if (-not [string]::IsNullOrWhiteSpace($Hotkey)) {
        $lnk.Hotkey = $Hotkey
    }
    $lnk.Save()

    [Console]::Error.WriteLine("Installed shortcut: $ShortcutPath (hotkey: $Hotkey)")
    [Console]::Error.WriteLine('Note: Explorer shortcut hotkeys work when the .lnk is on the Desktop or in Start Menu.')
    exit 0
}

Add-Type -AssemblyName System.Windows.Forms
Add-Type -AssemblyName System.Drawing

$img = $null
$outputImg = $null
$graphics = $null
$ms = $null
$encParams = $null

try {
    $img = [System.Windows.Forms.Clipboard]::GetImage()
    if ($null -eq $img) {
        [Console]::Error.WriteLine('No image found in the Windows clipboard.')
        exit 1
    }

    $outputImg = $img
    if ($MaxWidth -gt 0 -and $img.Width -gt $MaxWidth) {
        $newWidth = $MaxWidth
        $newHeight = [Math]::Max(1, [int][Math]::Round($img.Height * ($MaxWidth / [double]$img.Width)))
        $resized = New-Object System.Drawing.Bitmap $newWidth, $newHeight
        $graphics = [System.Drawing.Graphics]::FromImage($resized)
        $graphics.InterpolationMode = [System.Drawing.Drawing2D.InterpolationMode]::HighQualityBicubic
        $graphics.SmoothingMode = [System.Drawing.Drawing2D.SmoothingMode]::HighQuality
        $graphics.PixelOffsetMode = [System.Drawing.Drawing2D.PixelOffsetMode]::HighQuality
        $graphics.DrawImage($img, 0, 0, $newWidth, $newHeight)
        $graphics.Dispose()
        $graphics = $null
        $outputImg = $resized
    }

    $ms = New-Object System.IO.MemoryStream
    if ($Format -eq 'jpeg') {
        $codec = [System.Drawing.Imaging.ImageCodecInfo]::GetImageEncoders() |
            Where-Object { $_.MimeType -eq 'image/jpeg' } |
            Select-Object -First 1
        if ($null -eq $codec) {
            throw 'JPEG image encoder is unavailable.'
        }
        $encParams = New-Object System.Drawing.Imaging.EncoderParameters 1
        $encParams.Param[0] = New-Object System.Drawing.Imaging.EncoderParameter(
            [System.Drawing.Imaging.Encoder]::Quality,
            [long]$Quality
        )
        $outputImg.Save($ms, $codec, $encParams)
        $mime = 'image/jpeg'
    } else {
        $outputImg.Save($ms, [System.Drawing.Imaging.ImageFormat]::Png)
        $mime = 'image/png'
    }

    $bytes = $ms.ToArray()
    $dataUri = "data:$mime;base64," + [Convert]::ToBase64String($bytes)

    if ($Stdout) {
        [Console]::Out.Write($dataUri)
    } else {
        Set-Clipboard -Value $dataUri
    }

    $kb = [Math]::Round($bytes.Length / 1024.0, 1)
    $uriKb = [Math]::Round($dataUri.Length / 1024.0, 1)
    $dest = if ($Stdout) { 'stdout' } else { 'clipboard (press Ctrl+V in SSH)' }
    [Console]::Error.WriteLine(
        "Converted $($outputImg.Width)x$($outputImg.Height) $mime ($kb KB raw, $uriKb KB data URI) -> $dest"
    )
} finally {
    if ($null -ne $encParams) { $encParams.Dispose() }
    if ($null -ne $ms) { $ms.Dispose() }
    if ($null -ne $graphics) { $graphics.Dispose() }
    if ($null -ne $outputImg -and -not [object]::ReferenceEquals($outputImg, $img)) {
        $outputImg.Dispose()
    }
    if ($null -ne $img) { $img.Dispose() }
}
