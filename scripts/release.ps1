<#
.SYNOPSIS
检查、构建并打包 Windows x64 发布版。

.DESCRIPTION
使用 Cargo.toml 中的版本号，在 dist 中生成安装包与便携 ZIP，打印 SHA-256。
需要 Inno Setup 6.3 或更新版本。脚本通过 $env:ISCC、PATH 或常用安装目录查找 ISCC.exe。

.PARAMETER AllowDirty
允许工作区有未提交改动，供本地检查打包流程。

.PARAMETER SkipChecks
跳过格式、clippy 和测试。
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

function Build-ReleaseExecutable {
    $flagsVariable = 'RUSTFLAGS'
    $flagSeparator = ' '
    if (Test-Path Env:CARGO_ENCODED_RUSTFLAGS) {
        $flagsVariable = 'CARGO_ENCODED_RUSTFLAGS'
        $flagSeparator = [string][char]31
    }
    $originalFlags = [Environment]::GetEnvironmentVariable($flagsVariable)
    $staticCrtFlags = '-C', 'target-feature=+crt-static' -join $flagSeparator
    $releaseFlags = @($originalFlags, $staticCrtFlags) | Where-Object { $_ }

    Write-Host '==> cargo build --release (x86_64-pc-windows-msvc, static CRT)' -ForegroundColor Cyan
    try {
        [Environment]::SetEnvironmentVariable($flagsVariable, ($releaseFlags -join $flagSeparator))
        $artifacts = @(cargo build --release --locked --target x86_64-pc-windows-msvc --bin easicam `
                --message-format=json-render-diagnostics |
            ForEach-Object {
                $message = ConvertFrom-Json -InputObject $_
                if ($message.message.rendered) {
                    Write-Host $message.message.rendered -NoNewline
                }
                if ($message.reason -eq 'compiler-artifact' -and $message.target.name -eq 'easicam' `
                        -and $message.target.kind -contains 'bin' -and $message.executable) {
                    $message.executable
                }
            })
        if ($LASTEXITCODE -ne 0) { throw "cargo build failed (exit $LASTEXITCODE)" }
    } finally {
        if ($null -eq $originalFlags) {
            [Environment]::SetEnvironmentVariable($flagsVariable, [NullString]::Value)
        } else {
            [Environment]::SetEnvironmentVariable($flagsVariable, $originalFlags)
        }
    }
    if ($artifacts.Count -ne 1 -or -not (Test-Path -LiteralPath $artifacts[0] -PathType Leaf)) {
        throw 'Cargo did not report a single easicam executable'
    }
    return $artifacts[0]
}

$iscc = Find-Iscc

$dirty = git status --porcelain
if ($LASTEXITCODE -ne 0) { throw "git status failed (exit $LASTEXITCODE)" }
if ($dirty -and -not $AllowDirty) {
    throw "Uncommitted changes; commit them or pass -AllowDirty:`n$dirty"
}

$metadata = cargo metadata --no-deps --locked --format-version 1
if ($LASTEXITCODE -ne 0) { throw "cargo metadata failed (exit $LASTEXITCODE)" }
$version = ($metadata | ConvertFrom-Json).packages |
    Where-Object name -eq 'easicam' | Select-Object -ExpandProperty version
$numericVersion = ($version -split '[-+]', 2)[0]
if ($numericVersion -notmatch '^\d+\.\d+\.\d+$') {
    throw "Version '$version' in Cargo.toml must have a numeric x.y.z core"
}
Write-Host "EasiCam $version" -ForegroundColor Green

# 部分机器编译 windows crate 时需要更大的 rustc 线程栈。
if (-not $env:RUST_MIN_STACK) { $env:RUST_MIN_STACK = '268435456' }

if (-not $SkipChecks) {
    Step 'cargo fmt --check' { cargo fmt --check }
    Step 'cargo clippy' { cargo clippy --all-targets --locked -- -D warnings }
    Step 'cargo test' { cargo test --locked }
}
$appSource = Build-ReleaseExecutable
$portable = Join-Path $root 'dist/portable'
New-Item -ItemType Directory -Force -Path $portable | Out-Null
Copy-Item -LiteralPath $appSource -Destination "$portable/easicam.exe" -Force
Copy-Item -LiteralPath 'packaging/quit.cmd' -Destination "$portable/quit.cmd" -Force
Copy-Item -LiteralPath 'packaging/portable.txt' -Destination "$portable/使用说明.txt" -Force
Set-Content -LiteralPath "$portable/easicam.portable" -Value $version -Encoding ascii
$probe = Start-Process -FilePath "$portable/easicam.exe" -ArgumentList 'status' -Wait -PassThru
if ($probe.ExitCode -ne 0) { throw "Portable startup failed (exit $($probe.ExitCode))" }
Write-Host "Portable EXE SHA-256: $((Get-FileHash "$portable/easicam.exe" -Algorithm SHA256).Hash)"
# 只打包指定文件，排除启动检查产生的日志和本地试用数据。
$zip = Join-Path $root "dist/EasiCam-Portable-$version-x64.zip"
$files = @('easicam.exe', 'easicam.portable', 'quit.cmd', '使用说明.txt')
$paths = @($files | ForEach-Object { Join-Path $portable $_ })
Compress-Archive -LiteralPath $paths -DestinationPath $zip -Force
$archive = [System.IO.Compression.ZipFile]::OpenRead($zip)
try {
    $entries = @($archive.Entries | ForEach-Object { $_.FullName })
    if (Compare-Object $files $entries) { throw "Unexpected portable ZIP contents: $entries" }
} finally {
    $archive.Dispose()
}
Write-Host "Portable ZIP: $zip"
Write-Host "Portable ZIP SHA-256: $((Get-FileHash $zip -Algorithm SHA256).Hash)"
Step 'installer' {
    & $iscc /Q "/DAppVersion=$version" "/DAppNumericVersion=$numericVersion" "/DAppSource=$appSource" packaging\easicam.iss
}

$setup = Join-Path $root "dist\EasiCam-Setup-$version.exe"
$hash = (Get-FileHash $setup -Algorithm SHA256).Hash
Write-Host ''
Write-Host "Installer: $setup" -ForegroundColor Green
Write-Host "SHA-256:   $hash"
if (-not (git tag --list "v$version")) {
    Write-Host "Tag it when published: git tag v$version"
}
