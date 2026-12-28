# 只在一次性的 Windows 托管执行器上测试真实安装包，避免改动开发机的展台设置。
$ErrorActionPreference = 'Stop'
if ($env:GITHUB_ACTIONS -ne 'true' -or $env:RUNNER_ENVIRONMENT -ne 'github-hosted' -or !$IsWindows) {
    throw '此测试仅供 GitHub 托管的 Windows 执行器使用'
}
$installer = (Get-Item "$PSScriptRoot/../dist/EasiCam-Setup-*.exe").FullName
$target = Join-Path $env:RUNNER_TEMP 'EasiCam Test'
$exe = Join-Path $target 'easicam.exe'
$original = 'C:\Program Files (x86)\Seewo\EasiCamera.exe'
$machine = [Microsoft.Win32.RegistryKey]::OpenBaseKey('LocalMachine', 'Registry32')
$key = 'Software\Seewo\EasiCamera'
if ($machine.OpenSubKey($key) -or (Test-Path $target)) {
    throw '执行器已有展台，停止安装测试'
}

function Invoke-Setup([string] $File, [string] $Options, [int] $ExpectedExit = 0) {
    $process = Start-Process -FilePath $File -ArgumentList "/VERYSILENT /SUPPRESSMSGBOXES /NORESTART $Options" -WindowStyle Hidden -Wait -PassThru
    if ($process.ExitCode -ne $ExpectedExit) { throw "安装程序预期退出码 $ExpectedExit，实际为 $($process.ExitCode)" }
}
function Install-Camera([string] $Tasks) {
    Invoke-Setup $installer "/ALLUSERS /DIR=`"$target`" /TASKS=`"$Tasks`""
}
function Assert-Entry([string] $Expected) {
    $camera = $machine.OpenSubKey($key)
    if ($null -eq $camera) { throw '找不到展台注册表项' }
    try {
        $actual = $camera.GetValue('ExePath')
    } finally {
        $camera.Dispose()
    }
    if ($actual -ne $Expected) { throw "白板入口应为 $Expected，实际为 $actual" }
}
function Set-Entry([string] $Value) {
    $camera = $machine.CreateSubKey($key)
    $camera.SetValue('ExePath', $Value)
    $camera.Dispose()
}

Set-Entry $original
Install-Camera 'desktopicon'
# 从同一个工作目录启动安装版和解压副本，验证识别使用 EXE 路径和安装记录。
$copy = Join-Path $env:RUNNER_TEMP 'EasiCam Portable Check'
New-Item -ItemType Directory -Path $copy | Out-Null
Copy-Item -LiteralPath $exe -Destination "$copy/easicam.exe"
foreach ($app in @($exe, "$copy/easicam.exe")) {
    $process = Start-Process -FilePath $app -ArgumentList 'status' -WorkingDirectory $copy -Wait -PassThru
    if ($process.ExitCode -ne 0) { throw "启动检查失败 $app" }
}
if ((Test-Path "$target/Data/logs/current.log") -or !(Test-Path "$copy/Data/logs/current.log")) {
    throw '安装目录和便携副本未正确区分'
}
Assert-Entry $original
# 模拟其他会话仍在占用程序。Inno 在准备阶段返回 7，不能替换程序或接管白板。
$lock = [IO.File]::Open($exe, 'Open', 'Read', 'Read')
try {
    Invoke-Setup $installer "/ALLUSERS /DIR=`"$target`" /TASKS=`"whiteboard`"" 7
    Assert-Entry $original
} finally {
    $lock.Dispose()
}
Install-Camera 'whiteboard'
Assert-Entry $exe
# 重装不能把原路径备份覆盖为自己的路径。
Install-Camera 'whiteboard'
Install-Camera 'desktopicon'
Assert-Entry $original
Install-Camera 'whiteboard'
Invoke-Setup "$target\unins000.exe" ''
Assert-Entry $original
# 第三方更新了入口，卸载时须保留新值。
Install-Camera 'whiteboard'
Set-Entry 'C:\NewCamera.exe'
Invoke-Setup "$target\unins000.exe" ''
Assert-Entry 'C:\NewCamera.exe'
$machine.Dispose()
