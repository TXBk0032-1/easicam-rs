<#
.SYNOPSIS
Build a release: check, test, build, and make the installer.

.DESCRIPTION
Only releases make the installer; everyday builds and tests do not need it.
The version comes from Cargo.toml. The installer lands in dist\
as EasiCam-Setup-<version>.exe, with its SHA-256 printed.

Needs Inno Setup 6 (winget install JRSoftware.InnoSetup). ISCC.exe is found
on PATH, in the usual install folders, or through $env:ISCC.

.PARAMETER AllowDirty
Build even with uncommitted changes (the result is not a real release).

.PARAMETER SkipChecks
Skip fmt, clippy and tests, e.g. when CI has just run them.
#>
param(
    [switch]$AllowDirty,
    [switch]$SkipChecks
)

$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
Set-Location $root

function Step([string]$name, [scriptblock]$run) {
    Write-Host "==> $name" -ForegroundColor Cyan
    & $run
    if ($LASTEXITCODE -ne 0) { throw "$name failed (exit $LASTEXITCODE)" }
}

function Find-Iscc {
    if ($env:ISCC -and (Test-Path $env:ISCC)) { return $env:ISCC }
    $onPath = Get-Command ISCC.exe -ErrorAction SilentlyContinue
    if ($onPath) { return $onPath.Source }
    foreach ($dir in @(
            "${env:ProgramFiles(x86)}\Inno Setup 6",
            "$env:ProgramFiles\Inno Setup 6",
            "$env:LOCALAPPDATA\Programs\Inno Setup 6")) {
        $exe = Join-Path $dir 'ISCC.exe'
        if (Test-Path $exe) { return $exe }
    }
    throw 'Inno Setup 6 not found: winget install JRSoftware.InnoSetup, or set $env:ISCC'
}

$iscc = Find-Iscc

$dirty = git status --porcelain
if ($dirty -and -not $AllowDirty) {
    throw "Uncommitted changes; commit them or pass -AllowDirty:`n$dirty"
}

$version = (cargo metadata --no-deps --format-version 1 | ConvertFrom-Json).packages |
    Where-Object name -eq 'easicam' | Select-Object -ExpandProperty version
if ($version -notmatch '^\d+\.\d+\.\d+$') {
    throw "Version '$version' in Cargo.toml must be plain x.y.z for the installer"
}
Write-Host "EasiCam $version" -ForegroundColor Green

# Some machines overflow rustc's stack compiling the windows crate.
if (-not $env:RUST_MIN_STACK) { $env:RUST_MIN_STACK = '268435456' }

if (-not $SkipChecks) {
    Step 'cargo fmt --check' { cargo fmt --check }
    Step 'cargo clippy' { cargo clippy --all-targets --locked -- -D warnings }
    Step 'cargo test' { cargo test --locked }
}
Step 'cargo build --release' { cargo build --release --locked }
Step 'installer' { & $iscc /Q "/DAppVersion=$version" packaging\easicam.iss }

$setup = Join-Path $root "dist\EasiCam-Setup-$version.exe"
$hash = (Get-FileHash $setup -Algorithm SHA256).Hash
Write-Host ''
Write-Host "Installer: $setup" -ForegroundColor Green
Write-Host "SHA-256:   $hash"
if (-not (git tag --list "v$version")) {
    Write-Host "Tag it when published: git tag v$version"
}
