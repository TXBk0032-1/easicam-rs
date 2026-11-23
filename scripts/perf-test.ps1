<#
.SYNOPSIS
Measure where the live picture loses frames on a real presenter (SC06).

.DESCRIPTION
For each size it runs `easicam probe <size> --native` (the device's own frame rate,
undecoded) and `easicam probe <size>` (decoded and converted to BGRA, as the app
does). With -Window it then starts the app, waits while you use it at the size you
want to check, and collects the `perf` lines the app logs every 10 s: capture
(read/decode, convert, frames the window had not taken yet) and window (upload,
draw, arrival to screen). The window times both ways of getting frames onto the
GPU on its first frames and keeps the faster; -Upload copy or -Upload texture
names one instead, to compare. Before the camera runs, `probe --upload` times this GPU on both ways
without opening any camera.

The presenter must be free: close the original EasiCamera first. The script stops
EasiCam's resident process itself. No frames are saved.

.EXAMPLE
.\perf-test.ps1 -Exe .\easicam.exe -Sizes 3264x2448,1920x1080 -Window
#>
[CmdletBinding()]
param(
    [string]$Exe = (Join-Path $PSScriptRoot '..\target\release\easicam.exe'),
    [string[]]$Sizes = @('3264x2448', '1920x1080'),
    [switch]$Window,
    [int]$WindowSeconds = 45,
    [ValidateSet('auto', 'texture', 'copy')]
    [string]$Upload = 'auto',
    [string]$Report = (Join-Path $env:TEMP ("easicam-perf-{0:yyyyMMdd-HHmmss}.txt" -f (Get-Date)))
)

$ErrorActionPreference = 'Stop'
$exePath = (Resolve-Path -LiteralPath $Exe).ProviderPath
# `powershell -File` passes `-Sizes a,b` as one string.
$Sizes = @($Sizes | ForEach-Object { $_ -split ',' } | Where-Object { $_ })
$log = Join-Path $env:APPDATA 'easicam\logs\current.log'

function Write-Report([string]$text) {
    Write-Host $text
    Add-Content -LiteralPath $Report -Value $text -Encoding UTF8
}

function Invoke-EasiCam([string[]]$arguments) {
    # The release build is a GUI program: its output only comes through a pipe. Its
    # log lines go to stderr, which Windows PowerShell would otherwise turn into errors.
    $ErrorActionPreference = 'Continue'
    $output = & $exePath @arguments 2>&1 | ForEach-Object { $_.ToString() }
    [pscustomobject]@{ Code = $LASTEXITCODE; Output = @($output) }
}

if (Get-Process -Name 'EasiCamera' -ErrorAction SilentlyContinue) {
    throw 'The original EasiCamera is running and holds the presenter; close it first.'
}

Write-Report "EasiCam perf test $(Get-Date -Format s) on $env:COMPUTERNAME"
Write-Report "exe: $exePath ($((Get-Item -LiteralPath $exePath).LastWriteTime))"
Write-Report "cpu: $((Get-CimInstance Win32_Processor).Name)"
Write-Report "gpu: $(((Get-CimInstance Win32_VideoController).Name) -join '; ')"
$screens = Get-CimInstance Win32_VideoController |
    Where-Object CurrentHorizontalResolution |
    ForEach-Object { "$($_.CurrentHorizontalResolution)x$($_.CurrentVerticalResolution)@$($_.CurrentRefreshRate)Hz" }
Write-Report "screens: $($screens -join '; ')"

$quit = Invoke-EasiCam @('quit')
Write-Report "quit: $($quit.Output -join ' ')"
Start-Sleep -Seconds 2

Write-Report ''
Write-Report '== GPU upload, no camera =='
foreach ($size in @($Sizes | Select-Object -First 1)) {
    (Invoke-EasiCam @('probe', $size, '--upload')).Output | ForEach-Object { Write-Report $_ }
}

$listed = $false
foreach ($size in $Sizes) {
    Write-Report ''
    Write-Report "== $size, undecoded =="
    $native = Invoke-EasiCam @('probe', $size, '--native')
    if (-not $listed) {
        # The first run also lists the cameras and every format the presenter offers.
        $native.Output | ForEach-Object { Write-Report $_ }
        $listed = $true
    } else {
        $native.Output | Where-Object { $_ -match '^(opened|native|settings|no )' } |
            ForEach-Object { Write-Report $_ }
    }
    Write-Report "== $size, decoded to BGRA =="
    $decoded = Invoke-EasiCam @('probe', $size)
    $decoded.Output | Where-Object { $_ -notmatch '^(camera |  )' -or $_ -match '^\s+\d' } |
        ForEach-Object { Write-Report $_ }
}

if ($Window) {
    Write-Report ''
    Write-Report "== app window, $WindowSeconds s, upload $Upload =="
    $since = Get-Date
    # The resident process the launcher starts inherits this.
    if ($Upload -eq 'auto') {
        Remove-Item Env:EASICAM_UPLOAD -ErrorAction SilentlyContinue
    } else {
        $env:EASICAM_UPLOAD = $Upload
    }
    Start-Process -FilePath $exePath -ArgumentList 'show'
    Write-Host "Use the app now at the resolution to check (writing on it too, if you like)."
    Start-Sleep -Seconds $WindowSeconds
    Get-Content -LiteralPath $log -Encoding UTF8 |
        Where-Object {
            $_ -match '^(\S+ \S+)' -and
            [datetime]::ParseExact($Matches[1], 'yyyy-MM-dd HH:mm:ss.fff', $null) -ge $since -and
            $_ -match 'perf |opened |renderer:|capture output|live upload|live texture'
        } |
        ForEach-Object { Write-Report $_ }
    # End the session normally: a killed one leaves a recovery prompt that holds the
    # next start's window until someone answers it.
    $quit = Invoke-EasiCam @('quit')
    Write-Report "quit: $($quit.Output -join ' ')"
}

Write-Host ''
Write-Host "Report: $Report"
