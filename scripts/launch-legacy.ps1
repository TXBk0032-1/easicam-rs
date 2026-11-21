<#
.SYNOPSIS
Wait for EasiCam to release the camera, then launch the legacy presenter.
.EXAMPLE
.\scripts\launch-legacy.ps1 -OldExe 'C:\Program Files\Seewo\EasiCamera.exe'
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)]
    [string]$OldExe,

    [string]$EasiCamExe = (Join-Path $PSScriptRoot '..\target\release\easicam.exe')
)

$ErrorActionPreference = 'Stop'
$oldPath = (Resolve-Path -LiteralPath $OldExe).ProviderPath
$easiCamPath = (Resolve-Path -LiteralPath $EasiCamExe).ProviderPath
if (-not (Test-Path -LiteralPath $oldPath -PathType Leaf)) {
    throw "Legacy executable is not a file: $oldPath"
}
if (-not (Test-Path -LiteralPath $easiCamPath -PathType Leaf)) {
    throw "EasiCam executable is not a file: $easiCamPath"
}

# `release` acknowledges the capture-thread barrier, not just pipe delivery.
$releaseOutput = @(& $easiCamPath release 2>&1)
$releaseExitCode = $LASTEXITCODE
$releaseReply = ($releaseOutput | ForEach-Object { $_.ToString() }) -join "`n"
$releaseReply = $releaseReply.Trim()
if ($releaseExitCode -ne 0 -or $releaseReply -cnotin @('released', 'not running')) {
    throw "Camera release was not confirmed (exit=$releaseExitCode): $releaseReply"
}

Start-Process -FilePath $oldPath -WorkingDirectory (Split-Path -Parent $oldPath)
