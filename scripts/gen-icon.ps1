param(
    [string]$OutPath = "$PSScriptRoot\..\assets\zerocast.ico"
)

$ErrorActionPreference = "Stop"
Add-Type -AssemblyName System.Drawing

$outDir = Split-Path -Parent $OutPath
New-Item -ItemType Directory -Force -Path $outDir | Out-Null

function New-ZeroCastPngBytes {
    param([int]$Size)

    $bmp = New-Object System.Drawing.Bitmap($Size, $Size, [System.Drawing.Imaging.PixelFormat]::Format32bppArgb)
    $g = [System.Drawing.Graphics]::FromImage($bmp)
    $g.SmoothingMode = [System.Drawing.Drawing2D.SmoothingMode]::AntiAlias
    $g.InterpolationMode = [System.Drawing.Drawing2D.InterpolationMode]::HighQualityBicubic
    $g.Clear([System.Drawing.Color]::Transparent)

    $pad = [float]($Size * 0.06)
    $w = [float]($Size - 2 * $pad)
    $r = [float]($Size * 0.22)

    $path = New-Object System.Drawing.Drawing2D.GraphicsPath
    $d = $r * 2
    $path.AddArc($pad, $pad, $d, $d, 180, 90)
    $path.AddArc($pad + $w - $d, $pad, $d, $d, 270, 90)
    $path.AddArc($pad + $w - $d, $pad + $w - $d, $d, $d, 0, 90)
    $path.AddArc($pad, $pad + $w - $d, $d, $d, 90, 90)
    $path.CloseFigure()

    $rect = New-Object System.Drawing.RectangleF($pad, $pad, $w, $w)
    $bgBrush = New-Object System.Drawing.Drawing2D.LinearGradientBrush(
        $rect,
        [System.Drawing.Color]::FromArgb(255, 14, 21, 36),
        [System.Drawing.Color]::FromArgb(255, 22, 37, 68),
        45.0
    )
    $g.FillPath($bgBrush, $path)

    $borderPen = New-Object System.Drawing.Pen([System.Drawing.Color]::FromArgb(180, 56, 189, 248), [Math]::Max(1.0, $Size * 0.045))
    $g.DrawPath($borderPen, $path)

    # Stylized Z lightning/cast glyph
    $stroke = [Math]::Max(2.0, $Size * 0.13)
    $zPen = New-Object System.Drawing.Pen([System.Drawing.Color]::FromArgb(255, 56, 189, 248), $stroke)
    $zPen.StartCap = [System.Drawing.Drawing2D.LineCap]::Round
    $zPen.EndCap = [System.Drawing.Drawing2D.LineCap]::Round
    $zPen.LineJoin = [System.Drawing.Drawing2D.LineJoin]::Round

    $x1 = [float]($Size * 0.28)
    $x2 = [float]($Size * 0.72)
    $y1 = [float]($Size * 0.29)
    $y2 = [float]($Size * 0.71)
    $pts = [System.Drawing.PointF[]]@(
        (New-Object System.Drawing.PointF($x1, $y1)),
        (New-Object System.Drawing.PointF($x2, $y1)),
        (New-Object System.Drawing.PointF($x1, $y2)),
        (New-Object System.Drawing.PointF($x2, $y2))
    )
    $g.DrawLines($zPen, $pts)

    # Subtle cyan signal dot at top-right
    $dotSize = [float]([Math]::Max(2.0, $Size * 0.14))
    $dotBrush = New-Object System.Drawing.SolidBrush([System.Drawing.Color]::FromArgb(255, 34, 211, 238))
    $g.FillEllipse($dotBrush, [float]($Size * 0.70), [float]($Size * 0.17), $dotSize, $dotSize)

    $dotBrush.Dispose()
    $zPen.Dispose()
    $borderPen.Dispose()
    $bgBrush.Dispose()
    $path.Dispose()
    $g.Dispose()

    $ms = New-Object System.IO.MemoryStream
    $bmp.Save($ms, [System.Drawing.Imaging.ImageFormat]::Png)
    $bmp.Dispose()
    return ,$ms.ToArray()
}

$sizes = @(16, 32, 48, 256)
$entries = @()
foreach ($s in $sizes) {
    $entries += ,@{ Size = $s; Bytes = (New-ZeroCastPngBytes -Size $s) }
}

$fs = [System.IO.File]::Create($OutPath)
$bw = New-Object System.IO.BinaryWriter($fs)

# ICONDIR header: reserved=0, type=1 (icon), count
$bw.Write([uint16]0)
$bw.Write([uint16]1)
$bw.Write([uint16]$entries.Count)

$offset = 6 + (16 * $entries.Count)
foreach ($e in $entries) {
    $b = if ($e.Size -ge 256) { [byte]0 } else { [byte]$e.Size }
    $bw.Write($b)                     # bWidth
    $bw.Write($b)                     # bHeight
    $bw.Write([byte]0)                # bColorCount
    $bw.Write([byte]0)                # bReserved
    $bw.Write([uint16]1)              # wPlanes
    $bw.Write([uint16]32)             # wBitCount
    $bw.Write([uint32]$e.Bytes.Length)# dwBytesInRes
    $bw.Write([uint32]$offset)        # dwImageOffset
    $offset += $e.Bytes.Length
}

foreach ($e in $entries) {
    $bw.Write($e.Bytes)
}

$bw.Flush()
$bw.Dispose()
$fs.Dispose()

Write-Output "Generated icon: $OutPath ($((Get-Item $OutPath).Length) bytes)"
