# Renders the multi-size ICO; keep the geometry and palette aligned with assets/darkboard-window.svg.
[CmdletBinding()]
param(
    [string]$OutputPath = (Join-Path $PSScriptRoot "..\assets\darkboard-app.ico"),
    [string]$PreviewPath
)

$ErrorActionPreference = "Stop"
Add-Type -AssemblyName System.Drawing

function New-RoundedPath {
    param([single]$X, [single]$Y, [single]$Width, [single]$Height, [single]$Radius)
    $path = [System.Drawing.Drawing2D.GraphicsPath]::new()
    $diameter = $Radius * 2
    $path.AddArc($X, $Y, $diameter, $diameter, 180, 90)
    $path.AddArc($X + $Width - $diameter, $Y, $diameter, $diameter, 270, 90)
    $path.AddArc($X + $Width - $diameter, $Y + $Height - $diameter, $diameter, $diameter, 0, 90)
    $path.AddArc($X, $Y + $Height - $diameter, $diameter, $diameter, 90, 90)
    $path.CloseFigure()
    return $path
}

function New-IconFrame {
    param([int]$Size)
    $bitmap = [System.Drawing.Bitmap]::new(
        $Size,
        $Size,
        [System.Drawing.Imaging.PixelFormat]::Format32bppArgb
    )
    $graphics = [System.Drawing.Graphics]::FromImage($bitmap)
    $graphics.SmoothingMode = [System.Drawing.Drawing2D.SmoothingMode]::AntiAlias
    $graphics.PixelOffsetMode = [System.Drawing.Drawing2D.PixelOffsetMode]::HighQuality
    $graphics.CompositingQuality = [System.Drawing.Drawing2D.CompositingQuality]::HighQuality
    $graphics.Clear([System.Drawing.Color]::Transparent)
    $graphics.ScaleTransform($Size / 256.0, $Size / 256.0)

    $tilePath = New-RoundedPath 10 10 236 236 52
    $tileRect = [System.Drawing.RectangleF]::new(10, 10, 236, 236)
    $tileBrush = [System.Drawing.Drawing2D.LinearGradientBrush]::new(
        $tileRect,
        [System.Drawing.ColorTranslator]::FromHtml("#14243A"),
        [System.Drawing.ColorTranslator]::FromHtml("#071521"),
        45.0
    )
    $tileBorder = [System.Drawing.Pen]::new([System.Drawing.ColorTranslator]::FromHtml("#2D526D"), 4.0)
    $graphics.FillPath($tileBrush, $tilePath)
    $graphics.DrawPath($tileBorder, $tilePath)

    $screenPath = New-RoundedPath 42 40 172 134 20
    $screenBrush = [System.Drawing.SolidBrush]::new([System.Drawing.ColorTranslator]::FromHtml("#071925"))
    $screenBorder = [System.Drawing.Pen]::new([System.Drawing.ColorTranslator]::FromHtml("#55DCFF"), 8.0)
    $graphics.FillPath($screenBrush, $screenPath)
    $graphics.DrawPath($screenBorder, $screenPath)

    $chart = [System.Drawing.Drawing2D.GraphicsPath]::new()
    $chart.AddLines([System.Drawing.PointF[]]@(
        [System.Drawing.PointF]::new(72, 137),
        [System.Drawing.PointF]::new(104, 107),
        [System.Drawing.PointF]::new(132, 125),
        [System.Drawing.PointF]::new(166, 83),
        [System.Drawing.PointF]::new(190, 105)
    ))
    $chartPen = [System.Drawing.Pen]::new([System.Drawing.ColorTranslator]::FromHtml("#A595C9"), 12.0)
    $chartPen.StartCap = [System.Drawing.Drawing2D.LineCap]::Round
    $chartPen.EndCap = [System.Drawing.Drawing2D.LineCap]::Round
    $chartPen.LineJoin = [System.Drawing.Drawing2D.LineJoin]::Round
    $graphics.DrawPath($chartPen, $chart)

    $standPen = [System.Drawing.Pen]::new([System.Drawing.ColorTranslator]::FromHtml("#55DCFF"), 9.0)
    $standPen.StartCap = [System.Drawing.Drawing2D.LineCap]::Round
    $standPen.EndCap = [System.Drawing.Drawing2D.LineCap]::Round
    $graphics.DrawLine($standPen, 128, 174, 128, 200)
    $graphics.DrawLine($standPen, 91, 207, 165, 207)

    $statusBrush = [System.Drawing.SolidBrush]::new([System.Drawing.ColorTranslator]::FromHtml("#7FE1C2"))
    $graphics.FillEllipse($statusBrush, 182, 53, 16, 16)

    $stream = [System.IO.MemoryStream]::new()
    $bitmap.Save($stream, [System.Drawing.Imaging.ImageFormat]::Png)
    $bytes = $stream.ToArray()

    $statusBrush.Dispose()
    $standPen.Dispose()
    $chartPen.Dispose()
    $chart.Dispose()
    $screenBorder.Dispose()
    $screenBrush.Dispose()
    $screenPath.Dispose()
    $tileBorder.Dispose()
    $tileBrush.Dispose()
    $tilePath.Dispose()
    $graphics.Dispose()
    $bitmap.Dispose()
    $stream.Dispose()

    return ,$bytes
}

$sizes = @(16, 24, 32, 48, 64, 128, 256)
$frames = [System.Collections.Generic.List[object]]::new()
foreach ($size in $sizes) {
    $frames.Add([pscustomobject]@{ Size = $size; Data = (New-IconFrame $size) })
}

$directory = Split-Path -Parent ([System.IO.Path]::GetFullPath($OutputPath))
New-Item -ItemType Directory -Path $directory -Force | Out-Null
$stream = [System.IO.FileStream]::new(
    [System.IO.Path]::GetFullPath($OutputPath),
    [System.IO.FileMode]::Create,
    [System.IO.FileAccess]::Write
)
$writer = [System.IO.BinaryWriter]::new($stream)
try {
    $writer.Write([UInt16]0)
    $writer.Write([UInt16]1)
    $writer.Write([UInt16]$frames.Count)
    $dataOffset = 6 + 16 * $frames.Count
    foreach ($frame in $frames) {
        $dimension = if ($frame.Size -eq 256) { [byte]0 } else { [byte]$frame.Size }
        $writer.Write($dimension)
        $writer.Write($dimension)
        $writer.Write([byte]0)
        $writer.Write([byte]0)
        $writer.Write([UInt16]1)
        $writer.Write([UInt16]32)
        $writer.Write([UInt32]$frame.Data.Length)
        $writer.Write([UInt32]$dataOffset)
        $dataOffset += $frame.Data.Length
    }
    foreach ($frame in $frames) {
        $writer.Write([byte[]]$frame.Data)
    }
} finally {
    $writer.Dispose()
    $stream.Dispose()
}

if (-not [string]::IsNullOrWhiteSpace($PreviewPath)) {
    $preview = New-IconFrame 256
    [System.IO.File]::WriteAllBytes([System.IO.Path]::GetFullPath($PreviewPath), $preview)
}

Write-Output "Generated $OutputPath with $($frames.Count) PNG-backed icon sizes."