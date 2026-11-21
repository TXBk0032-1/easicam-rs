# Draws the application icon (an original design: a document camera over a sheet
# on a blue tile) at every icon size and writes icon-<size>.png plus easicam.ico.
# build.rs embeds the PNGs. Run with Windows PowerShell or pwsh:
#   powershell -NoProfile -File assets/icon/make-icon.ps1
Add-Type -AssemblyName System.Drawing
$dir = Split-Path -Parent $MyInvocation.MyCommand.Path
$sizes = 16, 20, 24, 32, 40, 48, 64, 128, 256

function RoundRect([float]$x, [float]$y, [float]$w, [float]$h, [float]$r) {
    $p = New-Object System.Drawing.Drawing2D.GraphicsPath
    $d = 2 * $r
    $p.AddArc($x, $y, $d, $d, 180, 90)
    $p.AddArc($x + $w - $d, $y, $d, $d, 270, 90)
    $p.AddArc($x + $w - $d, $y + $h - $d, $d, $d, 0, 90)
    $p.AddArc($x, $y + $h - $d, $d, $d, 90, 90)
    $p.CloseFigure()
    $p
}

function Draw-Icon([int]$size) {
    $bmp = New-Object System.Drawing.Bitmap $size, $size, ([System.Drawing.Imaging.PixelFormat]::Format32bppArgb)
    $g = [System.Drawing.Graphics]::FromImage($bmp)
    $g.SmoothingMode = 'AntiAlias'
    $g.PixelOffsetMode = 'HighQuality'
    $g.Clear([System.Drawing.Color]::Transparent)
    $s = $size / 256.0
    $g.ScaleTransform($s, $s)
    $small = $size -le 24

    # Tile: blue, lighter at the top.
    $tile = RoundRect 12 12 232 232 54
    $top = [System.Drawing.Color]::FromArgb(255, 38, 166, 242)
    $bottom = [System.Drawing.Color]::FromArgb(255, 9, 102, 196)
    $grad = New-Object System.Drawing.Drawing2D.LinearGradientBrush ([System.Drawing.PointF]::new(0, 12)), ([System.Drawing.PointF]::new(0, 244)), $top, $bottom
    $g.FillPath($grad, $tile)

    $white = [System.Drawing.Color]::White
    $whiteBrush = New-Object System.Drawing.SolidBrush $white
    $blue = [System.Drawing.Color]::FromArgb(255, 9, 102, 196)

    # Light from the lens onto the sheet.
    if (-not $small) {
        $beam = New-Object System.Drawing.Drawing2D.GraphicsPath
        $beam.AddPolygon([System.Drawing.PointF[]]@(
            [System.Drawing.PointF]::new(150, 92), [System.Drawing.PointF]::new(176, 92),
            [System.Drawing.PointF]::new(206, 158), [System.Drawing.PointF]::new(118, 158)))
        $g.FillPath((New-Object System.Drawing.SolidBrush ([System.Drawing.Color]::FromArgb(70, 255, 255, 255))), $beam)
    }

    # The sheet under the camera.
    $sheet = RoundRect 92 150 140 68 10
    $g.FillPath($whiteBrush, $sheet)
    if ($size -ge 48) {
        $line = New-Object System.Drawing.Pen ([System.Drawing.Color]::FromArgb(150, 38, 166, 242)), 9
        $line.StartCap = 'Round'; $line.EndCap = 'Round'
        $g.DrawLine($line, 112, 172, 196, 172)
        $g.DrawLine($line, 112, 196, 170, 196)
    }

    # Stand: base, upright arm and the boom to the camera head.
    $arm = New-Object System.Drawing.Pen $white, ($(if ($small) { 22 } else { 16 }))
    $arm.StartCap = 'Round'; $arm.EndCap = 'Round'; $arm.LineJoin = 'Round'
    $g.DrawLines($arm, [System.Drawing.PointF[]]@(
        [System.Drawing.PointF]::new(62, 206), [System.Drawing.PointF]::new(62, 62),
        [System.Drawing.PointF]::new(132, 62)))
    $g.FillPath($whiteBrush, (RoundRect 34 196 64 22 10))

    # Camera head with its lens facing down.
    $g.FillPath($whiteBrush, (RoundRect 118 44 90 44 14))
    if (-not $small) {
        $g.FillEllipse((New-Object System.Drawing.SolidBrush $blue), 149, 70, 28, 28)
        $g.FillEllipse($whiteBrush, 157, 78, 12, 12)
    }

    $g.Dispose()
    $bmp
}

$pngs = @()
foreach ($size in $sizes) {
    $bmp = Draw-Icon $size
    $path = Join-Path $dir "icon-$size.png"
    $bmp.Save($path, [System.Drawing.Imaging.ImageFormat]::Png)
    $bmp.Dispose()
    $pngs += , @($size, [System.IO.File]::ReadAllBytes($path))
}

# easicam.ico: PNG-compressed entries (Windows Vista and later).
$ms = New-Object System.IO.MemoryStream
$w = New-Object System.IO.BinaryWriter $ms
$w.Write([uint16]0); $w.Write([uint16]1); $w.Write([uint16]$pngs.Count)
$offset = 6 + 16 * $pngs.Count
foreach ($p in $pngs) {
    $dim = if ($p[0] -ge 256) { 0 } else { $p[0] }
    $w.Write([byte]$dim); $w.Write([byte]$dim); $w.Write([byte]0); $w.Write([byte]0)
    $w.Write([uint16]1); $w.Write([uint16]32)
    $w.Write([uint32]$p[1].Length); $w.Write([uint32]$offset)
    $offset += $p[1].Length
}
foreach ($p in $pngs) { $w.Write($p[1]) }
$w.Flush()
[System.IO.File]::WriteAllBytes((Join-Path $dir "easicam.ico"), $ms.ToArray())
"wrote $($pngs.Count) sizes to $dir"
