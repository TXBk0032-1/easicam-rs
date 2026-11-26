<#
.SYNOPSIS
Measure where the live picture loses frames on a real presenter (SC06).

.DESCRIPTION
Starts the app, waits while you use it, and collects the
`perf` lines the app logs every 10 s: capture
(read/decode, convert, frames the window had not taken yet) and window (upload,
draw, arrival to screen). Choose the resolution in the app.
Use -Upload copy or -Upload texture to compare the GPU upload methods.

The presenter must be free: close the original EasiCamera first. The script stops
EasiCam's resident process itself. No frames are saved.

.EXAMPLE
.\perf-test.ps1 -Exe .\easicam.exe
#>
[CmdletBinding()]
param(
    [string]$Exe = (Join-Path $PSScriptRoot '..\target\release\easicam.exe'),
    [int]$WindowSeconds = 45,
    [ValidateSet('auto', 'texture', 'copy')]
    [string]$Upload = 'auto',
    [string]$Report = (Join-Path $env:TEMP ("easicam-perf-{0:yyyyMMdd-HHmmss}.txt" -f (Get-Date)))
)

$ErrorActionPreference = 'Stop'
$exePath = (Resolve-Path -LiteralPath $Exe).ProviderPath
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
Write-Report "== app window, $WindowSeconds s, upload $Upload =="
$since = Get-Date
$previousUpload = $env:EASICAM_UPLOAD
try {
    if ($Upload -eq 'auto') {
        Remove-Item Env:EASICAM_UPLOAD -ErrorAction SilentlyContinue
    } else {
        $env:EASICAM_UPLOAD = $Upload
    }
    Start-Process -FilePath $exePath -ArgumentList 'show', '--debug'
    Write-Host "Use the app now at the resolution to check (writing on it too, if you like)."
    Start-Sleep -Seconds $WindowSeconds
    Get-Content -LiteralPath $log -Encoding UTF8 |
        Where-Object {
            $_ -match '^(\S+ \S+)' -and
            [datetime]::ParseExact($Matches[1], 'yyyy-MM-dd HH:mm:ss.fff', $null) -ge $since -and
            $_ -match 'perf |opened |renderer:|capture output|live upload|live texture'
        } |
        ForEach-Object { Write-Report $_ }
} finally {
    $env:EASICAM_UPLOAD = $previousUpload
    $quit = Invoke-EasiCam @('quit')
    Write-Report "quit: $($quit.Output -join ' ')"
}

Write-Host ''
Write-Host "Report: $Report"
