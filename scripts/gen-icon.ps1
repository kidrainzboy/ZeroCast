param(
    [string]$OutPath = "$PSScriptRoot\..\assets\zerocast.ico",
    [string]$AssetsDir = "$PSScriptRoot\..\assets"
)

$ErrorActionPreference = "Stop"
Add-Type -AssemblyName System.Drawing

$outDir = Split-Path -Parent $OutPath
New-Item -ItemType Directory -Force -Path $outDir | Out-Null
New-Item -ItemType Directory -Force -Path $AssetsDir | Out-Null

function New-SquirclePath {
    param([float]$X, [float]$Y, [float]$W, [float]$H, [float]$R)
    $d = $R * 2.0
    $p = New-Object System.Drawing.Drawing2D.GraphicsPath
    $p.AddArc($X, $Y, $d, $d, 180, 90)
    $p.AddArc($X + $W - $d, $Y, $d, $d, 270, 90)
    $p.AddArc($X + $W - $d, $Y + $H - $d, $d, $d, 0, 90)
    $p.AddArc($X, $Y + $H - $d, $d, $d, 90, 90)
    $p.CloseFigure()
    return $p
}

function Draw-ZeroCastIcon {
    param(
        [System.Drawing.Graphics]$Graphics,
        [float]$OriginX,
        [float]$OriginY,
        [float]$Size
    )

    $s = $Size / 128.0
    $tilePath = New-SquirclePath -X ($OriginX + 4.0 * $s) -Y ($OriginY + 4.0 * $s) -W (120.0 * $s) -H (120.0 * $s) -R (28.0 * $s)

    # Diagonal background gradient (#0A101D -> #12213D)
    $bgBrush = New-Object System.Drawing.Drawing2D.LinearGradientBrush(
        (New-Object System.Drawing.PointF(($OriginX + 8.0 * $s), ($OriginY + 6.0 * $s))),
        (New-Object System.Drawing.PointF(($OriginX + 120.0 * $s), ($OriginY + 122.0 * $s))),
        [System.Drawing.Color]::FromArgb(255, 10, 16, 29),
        [System.Drawing.Color]::FromArgb(255, 18, 33, 61)
    )
    $Graphics.FillPath($bgBrush, $tilePath)

    # Subtle radial cyan glow at top-right (76%, 22%)
    $glowPath = New-Object System.Drawing.Drawing2D.GraphicsPath
    $glowCx = $OriginX + 97.28 * $s
    $glowCy = $OriginY + 28.16 * $s
    $glowR = 76.8 * $s
    $glowPath.AddEllipse($glowCx - $glowR, $glowCy - $glowR, $glowR * 2.0, $glowR * 2.0)
    $glowBrush = New-Object System.Drawing.Drawing2D.PathGradientBrush($glowPath)
    $glowBrush.CenterColor = [System.Drawing.Color]::FromArgb(56, 56, 189, 248)
    $glowBrush.SurroundColors = @([System.Drawing.Color]::FromArgb(0, 56, 189, 248))

    $prevClip = $Graphics.Clip
    $Graphics.SetClip($tilePath)
    $Graphics.FillPath($glowBrush, $glowPath)

    # Top specular sheen
    $sheenBrush = New-Object System.Drawing.Drawing2D.LinearGradientBrush(
        (New-Object System.Drawing.PointF($OriginX, ($OriginY + 4.0 * $s))),
        (New-Object System.Drawing.PointF($OriginX, ($OriginY + 64.0 * $s))),
        [System.Drawing.Color]::FromArgb(30, 255, 255, 255),
        [System.Drawing.Color]::FromArgb(0, 255, 255, 255)
    )
    $Graphics.FillRectangle($sheenBrush, $OriginX + 4.0 * $s, $OriginY + 4.0 * $s, 120.0 * $s, 60.0 * $s)
    $Graphics.Clip = $prevClip

    # Inner rim stroke (#38BDF8 at 32% opacity)
    $rimWidth = [Math]::Max(1.0, 1.5 * $s)
    $rimInset = $OriginX + 4.75 * $s
    $rimPath = New-SquirclePath -X $rimInset -Y ($OriginY + 4.75 * $s) -W (118.5 * $s) -H (118.5 * $s) -R (27.25 * $s)
    $rimPen = New-Object System.Drawing.Pen([System.Drawing.Color]::FromArgb(82, 56, 189, 248), $rimWidth)
    $Graphics.DrawPath($rimPen, $rimPath)

    # Option 2A Zero-Frame (0+Z) Top-Left Bracket (#38BDF8)
    $bracketBrush = New-Object System.Drawing.SolidBrush([System.Drawing.Color]::FromArgb(255, 56, 189, 248))

    $tlPath = New-Object System.Drawing.Drawing2D.GraphicsPath
    $tlPath.AddLine($OriginX + 24.0 * $s, $OriginY + 86.0 * $s, $OriginX + 24.0 * $s, $OriginY + 42.0 * $s)
    $tlPath.AddArc($OriginX + 24.0 * $s, $OriginY + 26.0 * $s, 32.0 * $s, 32.0 * $s, 180, 90)
    $tlPath.AddLine($OriginX + 40.0 * $s, $OriginY + 26.0 * $s, $OriginX + 85.0 * $s, $OriginY + 26.0 * $s)
    $tlPath.AddLine($OriginX + 85.0 * $s, $OriginY + 26.0 * $s, $OriginX + 71.0 * $s, $OriginY + 40.0 * $s)
    $tlPath.AddLine($OriginX + 71.0 * $s, $OriginY + 40.0 * $s, $OriginX + 42.0 * $s, $OriginY + 40.0 * $s)
    $tlPath.AddArc($OriginX + 38.0 * $s, $OriginY + 40.0 * $s, 8.0 * $s, 8.0 * $s, 270, -90)
    $tlPath.AddLine($OriginX + 38.0 * $s, $OriginY + 44.0 * $s, $OriginX + 38.0 * $s, $OriginY + 73.0 * $s)
    $tlPath.CloseFigure()
    $Graphics.FillPath($bracketBrush, $tlPath)

    # Bottom-Right Bracket (#38BDF8)
    $brPath = New-Object System.Drawing.Drawing2D.GraphicsPath
    $brPath.AddLine($OriginX + 104.0 * $s, $OriginY + 42.0 * $s, $OriginX + 104.0 * $s, $OriginY + 86.0 * $s)
    $brPath.AddArc($OriginX + 72.0 * $s, $OriginY + 70.0 * $s, 32.0 * $s, 32.0 * $s, 0, 90)
    $brPath.AddLine($OriginX + 88.0 * $s, $OriginY + 102.0 * $s, $OriginX + 43.0 * $s, $OriginY + 102.0 * $s)
    $brPath.AddLine($OriginX + 43.0 * $s, $OriginY + 102.0 * $s, $OriginX + 57.0 * $s, $OriginY + 88.0 * $s)
    $brPath.AddLine($OriginX + 57.0 * $s, $OriginY + 88.0 * $s, $OriginX + 86.0 * $s, $OriginY + 88.0 * $s)
    $brPath.AddArc($OriginX + 82.0 * $s, $OriginY + 80.0 * $s, 8.0 * $s, 8.0 * $s, 90, -90)
    $brPath.AddLine($OriginX + 90.0 * $s, $OriginY + 84.0 * $s, $OriginX + 90.0 * $s, $OriginY + 55.0 * $s)
    $brPath.CloseFigure()
    $Graphics.FillPath($bracketBrush, $brPath)

    # Central diagonal Z beam (#22D3EE -> #38BDF8)
    $diagPath = New-Object System.Drawing.Drawing2D.GraphicsPath
    $diagPath.AddBezier(
        ($OriginX + 91.0 * $s), ($OriginY + 26.0 * $s),
        ($OriginX + 97.67 * $s), ($OriginY + 26.67 * $s),
        ($OriginX + 101.33 * $s), ($OriginY + 30.33 * $s),
        ($OriginX + 102.0 * $s), ($OriginY + 37.0 * $s)
    )
    $diagPath.AddLine($OriginX + 102.0 * $s, $OriginY + 37.0 * $s, $OriginX + 37.0 * $s, $OriginY + 102.0 * $s)
    $diagPath.AddBezier(
        ($OriginX + 37.0 * $s), ($OriginY + 102.0 * $s),
        ($OriginX + 30.33 * $s), ($OriginY + 101.33 * $s),
        ($OriginX + 26.67 * $s), ($OriginY + 97.67 * $s),
        ($OriginX + 26.0 * $s), ($OriginY + 91.0 * $s)
    )
    $diagPath.CloseFigure()

    $diagBrush = New-Object System.Drawing.Drawing2D.LinearGradientBrush(
        (New-Object System.Drawing.PointF(($OriginX + 94.0 * $s), ($OriginY + 28.0 * $s))),
        (New-Object System.Drawing.PointF(($OriginX + 34.0 * $s), ($OriginY + 100.0 * $s))),
        [System.Drawing.Color]::FromArgb(255, 34, 211, 238),
        [System.Drawing.Color]::FromArgb(255, 56, 189, 248)
    )
    $Graphics.FillPath($diagBrush, $diagPath)

    $diagBrush.Dispose()
    $diagPath.Dispose()
    $brPath.Dispose()
    $tlPath.Dispose()
    $bracketBrush.Dispose()
    $rimPen.Dispose()
    $rimPath.Dispose()
    $sheenBrush.Dispose()
    $glowBrush.Dispose()
    $glowPath.Dispose()
    $bgBrush.Dispose()
    $tilePath.Dispose()
}

function New-ZeroCastPngBytes {
    param([int]$Size)

    # Render at 4x (min 256px) for crisp anti-aliased downsampling
    $hiSize = [Math]::Max(256, $Size * 4)
    $hiBmp = New-Object System.Drawing.Bitmap($hiSize, $hiSize, [System.Drawing.Imaging.PixelFormat]::Format32bppArgb)
    $hg = [System.Drawing.Graphics]::FromImage($hiBmp)
    $hg.SmoothingMode = [System.Drawing.Drawing2D.SmoothingMode]::AntiAlias
    $hg.PixelOffsetMode = [System.Drawing.Drawing2D.PixelOffsetMode]::HighQuality
    $hg.Clear([System.Drawing.Color]::Transparent)
    Draw-ZeroCastIcon -Graphics $hg -OriginX 0.0 -OriginY 0.0 -Size ([float]$hiSize)
    $hg.Dispose()

    $bmp = New-Object System.Drawing.Bitmap($Size, $Size, [System.Drawing.Imaging.PixelFormat]::Format32bppArgb)
    $g = [System.Drawing.Graphics]::FromImage($bmp)
    $g.InterpolationMode = [System.Drawing.Drawing2D.InterpolationMode]::HighQualityBicubic
    $g.SmoothingMode = [System.Drawing.Drawing2D.SmoothingMode]::AntiAlias
    $g.PixelOffsetMode = [System.Drawing.Drawing2D.PixelOffsetMode]::HighQuality
    $g.Clear([System.Drawing.Color]::Transparent)
    $g.DrawImage($hiBmp, 0, 0, $Size, $Size)
    $g.Dispose()
    $hiBmp.Dispose()

    $ms = New-Object System.IO.MemoryStream
    $bmp.Save($ms, [System.Drawing.Imaging.ImageFormat]::Png)
    $bmp.Dispose()
    return ,$ms.ToArray()
}

function Save-InstallerWizardBmp {
    param([string]$Path)
    $w = 164
    $h = 314
    $bmp = New-Object System.Drawing.Bitmap($w, $h, [System.Drawing.Imaging.PixelFormat]::Format24bppRgb)
    $g = [System.Drawing.Graphics]::FromImage($bmp)
    $g.SmoothingMode = [System.Drawing.Drawing2D.SmoothingMode]::AntiAlias
    $g.TextRenderingHint = [System.Drawing.Text.TextRenderingHint]::AntiAliasGridFit
    $g.InterpolationMode = [System.Drawing.Drawing2D.InterpolationMode]::HighQualityBicubic

    $rect = New-Object System.Drawing.Rectangle(0, 0, $w, $h)
    $bgBrush = New-Object System.Drawing.Drawing2D.LinearGradientBrush(
        $rect,
        [System.Drawing.Color]::FromArgb(255, 10, 16, 29),
        [System.Drawing.Color]::FromArgb(255, 18, 33, 61),
        90.0
    )
    $g.FillRectangle($bgBrush, $rect)

    # Subtle top-right radial Sky glow
    $glowPath = New-Object System.Drawing.Drawing2D.GraphicsPath
    $glowPath.AddEllipse(24, -40, 220, 220)
    $glowBrush = New-Object System.Drawing.Drawing2D.PathGradientBrush($glowPath)
    $glowBrush.CenterColor = [System.Drawing.Color]::FromArgb(48, 56, 189, 248)
    $glowBrush.SurroundColors = @([System.Drawing.Color]::FromArgb(0, 56, 189, 248))
    $g.FillPath($glowBrush, $glowPath)

    # Centered 76x76 Option 2A icon (supersampled from 304x304)
    $iconHi = New-Object System.Drawing.Bitmap(304, 304, [System.Drawing.Imaging.PixelFormat]::Format32bppArgb)
    $ig = [System.Drawing.Graphics]::FromImage($iconHi)
    $ig.SmoothingMode = [System.Drawing.Drawing2D.SmoothingMode]::AntiAlias
    $ig.Clear([System.Drawing.Color]::Transparent)
    Draw-ZeroCastIcon -Graphics $ig -OriginX 0.0 -OriginY 0.0 -Size 304.0
    $ig.Dispose()
    $g.DrawImage($iconHi, 44, 72, 76, 76)
    $iconHi.Dispose()

    # ZeroCast wordmark (no tagline)
    $fontZero = New-Object System.Drawing.Font("Segoe UI", 17.0, [System.Drawing.FontStyle]::Bold, [System.Drawing.GraphicsUnit]::Point)
    $fontCast = New-Object System.Drawing.Font("Segoe UI", 17.0, [System.Drawing.FontStyle]::Regular, [System.Drawing.GraphicsUnit]::Point)
    $sf = New-Object System.Drawing.StringFormat([System.Drawing.StringFormat]::GenericTypographic)
    $sf.FormatFlags = [System.Drawing.StringFormatFlags]::MeasureTrailingSpaces

    $szZero = $g.MeasureString("Zero", $fontZero, 200, $sf)
    $szCast = $g.MeasureString("Cast", $fontCast, 200, $sf)
    $totalW = $szZero.Width + $szCast.Width
    $startX = ($w - $totalW) / 2.0
    $wordY = 164.0

    $brushWhite = New-Object System.Drawing.SolidBrush([System.Drawing.Color]::FromArgb(255, 250, 250, 250))
    $brushSky = New-Object System.Drawing.SolidBrush([System.Drawing.Color]::FromArgb(255, 56, 189, 248))
    $g.DrawString("Zero", $fontZero, $brushWhite, $startX, $wordY, $sf)
    $g.DrawString("Cast", $fontCast, $brushSky, $startX + $szZero.Width, $wordY, $sf)

    # Subtle accent divider line
    $divPen = New-Object System.Drawing.Pen([System.Drawing.Color]::FromArgb(140, 34, 211, 238), 2.0)
    $g.DrawLine($divPen, 54.0, 204.0, 110.0, 204.0)

    $divPen.Dispose()
    $brushSky.Dispose()
    $brushWhite.Dispose()
    $sf.Dispose()
    $fontCast.Dispose()
    $fontZero.Dispose()
    $glowBrush.Dispose()
    $glowPath.Dispose()
    $bgBrush.Dispose()
    $g.Dispose()

    $bmp.Save($Path, [System.Drawing.Imaging.ImageFormat]::Bmp)
    $bmp.Dispose()
}

function Save-InstallerSmallBmp {
    param([string]$Path)
    $w = 55
    $h = 58
    $bmp = New-Object System.Drawing.Bitmap($w, $h, [System.Drawing.Imaging.PixelFormat]::Format24bppRgb)
    $g = [System.Drawing.Graphics]::FromImage($bmp)
    $g.SmoothingMode = [System.Drawing.Drawing2D.SmoothingMode]::AntiAlias
    $g.InterpolationMode = [System.Drawing.Drawing2D.InterpolationMode]::HighQualityBicubic
    $g.Clear([System.Drawing.Color]::White)

    $iconHi = New-Object System.Drawing.Bitmap(256, 256, [System.Drawing.Imaging.PixelFormat]::Format32bppArgb)
    $ig = [System.Drawing.Graphics]::FromImage($iconHi)
    $ig.SmoothingMode = [System.Drawing.Drawing2D.SmoothingMode]::AntiAlias
    $ig.Clear([System.Drawing.Color]::Transparent)
    Draw-ZeroCastIcon -Graphics $ig -OriginX 0.0 -OriginY 0.0 -Size 256.0
    $ig.Dispose()

    # Centered 48x48 icon on 55x58 white canvas
    $g.DrawImage($iconHi, 3, 5, 48, 48)
    $iconHi.Dispose()
    $g.Dispose()

    $bmp.Save($Path, [System.Drawing.Imaging.ImageFormat]::Bmp)
    $bmp.Dispose()
}

$sizes = @(16, 24, 32, 48, 64, 128, 256)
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
    $bw.Write($b)                      # bWidth
    $bw.Write($b)                      # bHeight
    $bw.Write([byte]0)                 # bColorCount
    $bw.Write([byte]0)                 # bReserved
    $bw.Write([uint16]1)               # wPlanes
    $bw.Write([uint16]32)              # wBitCount
    $bw.Write([uint32]$e.Bytes.Length) # dwBytesInRes
    $bw.Write([uint32]$offset)         # dwImageOffset
    $offset += $e.Bytes.Length
}

foreach ($e in $entries) {
    $bw.Write($e.Bytes)
}

$bw.Flush()
$bw.Dispose()
$fs.Dispose()

$wizardBmp = Join-Path $AssetsDir "installer-wizard.bmp"
$smallBmp = Join-Path $AssetsDir "installer-small.bmp"
Save-InstallerWizardBmp -Path $wizardBmp
Save-InstallerSmallBmp -Path $smallBmp

Write-Output "Generated icon: $OutPath ($((Get-Item $OutPath).Length) bytes)"
Write-Output "Generated wizard banner: $wizardBmp ($((Get-Item $wizardBmp).Length) bytes)"
Write-Output "Generated small icon: $smallBmp ($((Get-Item $smallBmp).Length) bytes)"
