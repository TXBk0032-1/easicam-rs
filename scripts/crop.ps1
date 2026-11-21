# Crop a region of a PNG and optionally scale it up.
# usage: crop.ps1 -In a.png -Out b.png -X 0 -Y 1300 -W 2560 -H 140 [-Scale 1]
param([Parameter(Mandatory)][string]$In, [Parameter(Mandatory)][string]$Out,
      [int]$X, [int]$Y, [int]$W, [int]$H, [double]$Scale = 1)
Add-Type -AssemblyName System.Drawing
$src = [System.Drawing.Bitmap]::FromFile((Resolve-Path $In))
$dw = [int]($W * $Scale); $dh = [int]($H * $Scale)
$dst = New-Object System.Drawing.Bitmap $dw, $dh
$g = [System.Drawing.Graphics]::FromImage($dst)
$g.InterpolationMode = [System.Drawing.Drawing2D.InterpolationMode]::NearestNeighbor
$g.DrawImage($src, (New-Object System.Drawing.Rectangle 0, 0, $dw, $dh), (New-Object System.Drawing.Rectangle $X, $Y, $W, $H), [System.Drawing.GraphicsUnit]::Pixel)
$src.Dispose()
$dst.Save($Out, [System.Drawing.Imaging.ImageFormat]::Png)
"$dw x $dh -> $Out"
