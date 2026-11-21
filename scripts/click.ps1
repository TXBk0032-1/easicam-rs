# Click inside a window at client coordinates by posting mouse messages straight to it
# (works when the window cannot take the foreground), then screenshot it.
# usage: click.ps1 -Title 视频展台 -X 100 -Y 200 -Out shot.png [-Wait 600] [-Move]
param([Parameter(Mandatory)][string]$Title, [int]$X, [int]$Y, [string]$Out = "", [int]$Wait = 600, [switch]$Move)
Add-Type -TypeDefinition @"
using System; using System.Runtime.InteropServices;
public static class C {
  [DllImport("user32.dll")] public static extern bool SetProcessDPIAware();
  [DllImport("user32.dll")] public static extern bool PostMessageW(IntPtr h, uint m, IntPtr w, IntPtr l);
}
"@
[C]::SetProcessDPIAware() | Out-Null
$p = Get-Process | Where-Object { $_.MainWindowTitle -like "$Title*" } | Select-Object -First 1
if (-not $p) { throw "no window titled $Title" }
$h = $p.MainWindowHandle
$lp = [IntPtr](($Y -shl 16) -bor ($X -band 0xFFFF))
[C]::PostMessageW($h, 0x0200, [IntPtr]0, $lp) | Out-Null          # WM_MOUSEMOVE
if (-not $Move) {
  Start-Sleep -Milliseconds 40
  [C]::PostMessageW($h, 0x0201, [IntPtr]1, $lp) | Out-Null        # WM_LBUTTONDOWN
  Start-Sleep -Milliseconds 60
  [C]::PostMessageW($h, 0x0202, [IntPtr]0, $lp) | Out-Null        # WM_LBUTTONUP
}
Start-Sleep -Milliseconds $Wait
if ($Out) { & "$PSScriptRoot\shot.ps1" -Out $Out -Title $Title }
